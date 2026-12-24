//! The Gallery: every photo and video from the picture and video folders of
//! this PC and all folders inside them, in one list.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;

use crate::folder::{self, Folder, LoadStats, Loaded, ViewParams};
use crate::pages::Page;
use crate::winfs::{self, ATTR_DIRECTORY, ATTR_HIDDEN, RawEntry};
use crate::icons;
#[cfg(not(test))]
use crate::places;

const ATTR_REPARSE: u32 = 0x400;
/// A folder on a NAS that says nothing for this long is left out.
const SILENCE: Duration = Duration::from_secs(15);

/// The photos and videos of one folder.
type Batch = (PathBuf, Vec<RawEntry>);

fn is_media(name: &str) -> bool {
    let Some((_, ext)) = name.rsplit_once('.') else { return false };
    let ext = ext.to_lowercase();
    // Icons and vector drawings are images, but nobody's photos.
    !matches!(ext.as_str(), "ico" | "svg" | "ai")
        && matches!(icons::file(&ext, false), icons::Icon::FileImage | icons::Icon::FileVideo)
}

/// Folders without those that are inside another one of the list.
fn outermost(folders: Vec<PathBuf>) -> Vec<PathBuf> {
    let keys: Vec<String> = folders.iter().map(|f| winfs::path_key(f)).collect();
    let covered = |i: usize| {
        keys.iter().enumerate().any(|(j, other)| {
            let inside = keys[i].strip_prefix(other.as_str());
            j != i && inside.is_some_and(|rest| rest.starts_with('\\') || rest.is_empty() && j < i)
        })
    };
    folders.iter().enumerate().filter(|(i, _)| !covered(*i)).map(|(_, f)| f.clone()).collect()
}

/// Walks through one folder and everything below it.
fn walk(root: &Path, cancel: &AtomicBool, tx: &Sender<Batch>) {
    let mut waiting = vec![root.to_path_buf()];
    while let Some(dir) = waiting.pop() {
        // Folders without permission are skipped.
        let Ok(mut entries) = winfs::scan(&dir, cancel, |_| ()) else { continue };
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        entries.retain(|e| {
            let skip = e.attrs & ATTR_HIDDEN != 0 || e.name.starts_with('.');
            if !skip && e.attrs & ATTR_DIRECTORY != 0 {
                let path = dir.join(&e.name);
                // Links could lead in circles. Folders of OneDrive are not links.
                let link = e.attrs & ATTR_REPARSE != 0
                    && std::fs::symlink_metadata(winfs::long_path(&path)).map_or(true, |m| m.is_symlink());
                if !link {
                    waiting.push(path);
                }
            }
            !skip && e.attrs & ATTR_DIRECTORY == 0 && is_media(&e.name)
        });
        if !entries.is_empty() && tx.send((dir, entries)).is_err() {
            return;
        }
    }
}

/// Finds everything, with partial results on the way like a slow folder.
pub fn load(params: &ViewParams, cancel: &Arc<AtomicBool>, on_partial: impl FnMut(Loaded)) -> io::Result<Loaded> {
    #[cfg(not(test))]
    let folders = places::gallery_folders();
    #[cfg(test)]
    let folders = TEST_FOLDERS.lock().unwrap().clone();
    load_from(folders, params, cancel, on_partial)
}

/// Tests never look at the real photos of this PC.
#[cfg(test)]
pub static TEST_FOLDERS: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

fn load_from(
    folders: Vec<PathBuf>,
    params: &ViewParams,
    cancel: &Arc<AtomicBool>,
    mut on_partial: impl FnMut(Loaded),
) -> io::Result<Loaded> {
    let start = Instant::now();
    let (tx, rx) = crossbeam_channel::unbounded();
    for root in outermost(folders) {
        let (tx, cancel) = (tx.clone(), cancel.clone());
        std::thread::spawn(move || walk(&root, &cancel, &tx));
    }
    drop(tx);

    let finish = |found: Vec<Batch>, complete: bool| {
        let (scan, build_start) = (start.elapsed(), Instant::now());
        let folder = Folder::collect(Page::Gallery.path(), found);
        let view_start = Instant::now();
        let view = folder::compute_view(&folder, params);
        let stats = LoadStats { scan, build: view_start - build_start, view: view_start.elapsed() };
        Loaded { folder: Arc::new(folder), view, stats, complete }
    };
    let mut found: Vec<Batch> = Vec::new();
    let mut next = Duration::from_millis(250);
    // Ends when all folders are done, or when none of the rest says anything.
    while let Ok(batch) = rx.recv_timeout(SILENCE) {
        found.push(batch);
        if cancel.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if start.elapsed() >= next {
            on_partial(finish(found.clone(), false));
            next = start.elapsed() * 2;
        }
    }
    Ok(finish(found, true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folder::{GroupBy, SortBy};

    #[test]
    fn nested_folders_are_searched_once() {
        let folders = ["C:\\p", "C:\\p\\Camera", "D:\\v", "c:\\P", "C:\\pictures"].map(PathBuf::from);
        assert_eq!(outermost(folders.to_vec()), ["C:\\p", "D:\\v", "C:\\pictures"].map(PathBuf::from));
    }

    #[test]
    fn newest_first_by_month() {
        let dir = std::env::temp_dir().join(format!("fastfiles-walk-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("pics").join("trip")).unwrap();
        std::fs::create_dir_all(dir.join("vids")).unwrap();
        // Noon in the middle of a month, so no time zone moves it.
        let make = |name: &str, days: u64| {
            let file = std::fs::File::create(dir.join(name)).unwrap();
            let time = std::time::UNIX_EPOCH + Duration::from_secs(days * 86_400 + 43_200);
            file.set_modified(time).unwrap();
        };
        make("pics/old.jpg", 19_737); // 15 January 2024
        make("pics/trip/new.PNG", 19_797); // 15 March 2024
        make("vids/clip.mp4", 19_799); // 17 March 2024
        make("pics/notes.txt", 19_800);
        make("pics/.hidden.jpg", 19_800);
        make("pics/trip/new.jpg", 19_798);

        let params = ViewParams { sort: SortBy::Modified, descending: true, group: GroupBy::Month, ..Default::default() };
        let folders = vec![dir.join("pics"), dir.join("vids"), dir.join("missing")];
        let loaded = load_from(folders, &params, &Arc::default(), |_| ()).unwrap();
        let folder = &loaded.folder;
        let paths: Vec<PathBuf> = loaded.view.order.iter().map(|&id| folder.open_path(id)).collect();
        let expected = ["vids/clip.mp4", "pics/trip/new.jpg", "pics/trip/new.PNG", "pics/old.jpg"];
        assert_eq!(paths, expected.map(|p| dir.join(p.replace('/', "\\"))));
        let groups: Vec<_> = loaded.view.groups.iter().map(|g| (g.title.as_str(), g.start)).collect();
        assert_eq!(groups, [("March 2024", 0), ("January 2024", 3)]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

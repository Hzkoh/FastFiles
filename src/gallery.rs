//! The Gallery: every photo and video from the picture and video folders of
//! this PC and all folders inside them, in one list, by the date they were taken.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;

use crate::folder::{self, Folder, LoadStats, Loaded, ViewParams};
use crate::pages::Page;
use crate::winfs::{self, ATTR_CLOUD_ONLY, ATTR_DIRECTORY, ATTR_HIDDEN, RawEntry};
use crate::{exif, icons};
#[cfg(not(test))]
use crate::places;

/// A folder on a NAS that says nothing for this long is left out.
const SILENCE: Duration = Duration::from_secs(15);

/// The photos and videos of one folder.
type Batch = (PathBuf, Vec<RawEntry>);

/// When photos were taken, from the last times they were read. Each is known by a
/// number made of its path, size and date, so a changed file is read again.
#[derive(Default)]
struct Dates {
    file: Option<PathBuf>,
    /// 0: the photo does not say.
    known: HashMap<u64, u64>,
}

static DATES: Mutex<Option<Dates>> = Mutex::new(None);

/// Keeps the dates in this file from now on.
pub fn remember_dates_in(file: PathBuf) {
    let bytes = std::fs::read(&file).unwrap_or_default();
    let number = |b: &[u8]| u64::from_le_bytes(b.try_into().unwrap());
    let known = bytes.as_chunks::<16>().0.iter().map(|b| (number(&b[..8]), number(&b[8..]))).collect();
    *DATES.lock().unwrap() = Some(Dates { file: Some(file), known });
}

/// Forgets files that are not in the Gallery any more, and saves the rest.
fn save_dates(used: &[u64]) {
    let mut dates = DATES.lock().unwrap();
    let dates = dates.get_or_insert_default();
    let known = std::mem::take(&mut dates.known);
    dates.known = used.iter().filter_map(|key| Some((*key, *known.get(key)?))).collect();
    if let Some(file) = &dates.file {
        let bytes: Vec<u8> =
            dates.known.iter().flat_map(|(key, taken)| [key.to_le_bytes(), taken.to_le_bytes()]).flatten().collect();
        // Without it, everything only has to be read again.
        let part = file.with_extension("part");
        let _ = std::fs::write(&part, bytes).and_then(|()| std::fs::rename(&part, file));
    }
}

/// FNV-1a, which gives the same number in every version of this program.
fn key_of(dir: &Path, entry: &RawEntry) -> u64 {
    let path = winfs::path_key(&dir.join(&entry.name));
    let bytes = path.bytes().chain(entry.size.to_le_bytes()).chain(entry.modified.to_le_bytes());
    bytes.fold(0xCBF2_9CE4_8422_2325, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01B3))
}

/// The date of each photo, in the order of `found`. Files that are only online are
/// not opened, because that would download them. `on_some` gets the dates known so
/// far now and then.
fn read_dates(found: &[Batch], cancel: &Arc<AtomicBool>, mut on_some: impl FnMut(Vec<u64>)) -> Vec<u64> {
    let files: Vec<(&Path, &RawEntry)> =
        found.iter().flat_map(|(dir, entries)| entries.iter().map(move |e| (dir.as_path(), e))).collect();
    let keys: Vec<u64> = files.iter().map(|(dir, entry)| key_of(dir, entry)).collect();
    let dates = |keys: &[u64]| -> Vec<u64> {
        let known = DATES.lock().unwrap();
        let taken = |key| known.as_ref().and_then(|d| d.known.get(key)).copied().filter(|&t| t != 0);
        keys.iter().zip(&files).map(|(key, (_, entry))| taken(key).unwrap_or(entry.modified)).collect()
    };
    let missing: Vec<(u64, PathBuf)> = {
        let known = DATES.lock().unwrap();
        let is_known = |key| known.as_ref().is_some_and(|d| d.known.contains_key(key));
        let new = keys.iter().zip(&files).filter(|(key, (_, e))| e.attrs & ATTR_CLOUD_ONLY == 0 && !is_known(key));
        new.map(|(key, (dir, entry))| (*key, dir.join(&entry.name))).collect()
    };
    if missing.is_empty() {
        return dates(&keys);
    }

    // Own threads, since a file on a NAS that is off can block one for a long time.
    let (missing, next) = (Arc::new(missing), Arc::new(AtomicUsize::new(0)));
    let (tx, rx) = crossbeam_channel::unbounded();
    for _ in 0..8 {
        let (missing, next, tx, cancel) = (missing.clone(), next.clone(), tx.clone(), cancel.clone());
        std::thread::spawn(move || {
            winfs::lower_thread_priority();
            while let Some((key, path)) = missing.get(next.fetch_add(1, Ordering::Relaxed)) {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                // A damaged file must not end the others.
                let taken = std::panic::catch_unwind(|| exif::taken(path)).ok().flatten().unwrap_or(0);
                if tx.send((*key, taken)).is_err() {
                    return;
                }
            }
        });
    }
    drop(tx);
    let mut shown = Instant::now();
    while let Ok((key, taken)) = rx.recv_timeout(SILENCE) {
        DATES.lock().unwrap().get_or_insert_default().known.insert(key, taken);
        if shown.elapsed() > Duration::from_secs(2) && !cancel.load(Ordering::Relaxed) {
            on_some(dates(&keys));
            shown = Instant::now();
        }
    }
    if !cancel.load(Ordering::Relaxed) {
        save_dates(&keys);
    }
    dates(&keys)
}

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
                if !winfs::is_link(&path, e.attrs) {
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

    let finish = |found: Vec<Batch>, dates: Vec<u64>, complete: bool| {
        let (scan, build_start) = (start.elapsed(), Instant::now());
        let mut folder = Folder::collect(Page::Gallery.path(), found);
        folder.set_dates(dates.into_iter());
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
            on_partial(finish(found.clone(), Vec::new(), false));
            next = start.elapsed() * 2;
        }
    }
    let dates = read_dates(&found, cancel, |some| on_partial(finish(found.clone(), some, false)));
    if cancel.load(Ordering::Relaxed) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(finish(found, dates, true))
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

        // The date taken counts more than the date of the file, which copying changes.
        let mut photo = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut exif = b"II*\0\x08\0\0\0\x01\0\x03\x90\x02\0\x14\0\0\0\x1a\0\0\0\0\0\0\0".to_vec();
        exif.extend(b"2023:07:04 09:30:15\0");
        photo.extend((exif.len() as u32).to_be_bytes());
        photo.extend(b"eXIf");
        photo.extend(exif);
        std::fs::write(dir.join("pics").join("taken.png"), photo).unwrap();
        let groups = || -> Vec<String> {
            let loaded = load_from(vec![dir.join("pics")], &params, &Arc::default(), |_| ()).unwrap();
            loaded.view.groups.iter().map(|g| g.title.clone()).collect()
        };
        assert_eq!(groups(), ["March 2024", "January 2024", "July 2023"]);

        // Kept for the next start.
        let cache = dir.join("dates.bin");
        let entry = winfs::scan(&dir.join("pics"), &AtomicBool::new(false), |_| ()).unwrap();
        let key = key_of(&dir.join("pics"), entry.iter().find(|e| e.name == "taken.png").unwrap());
        remember_dates_in(cache.clone());
        assert_eq!(groups().len(), 3);
        remember_dates_in(cache);
        let known = DATES.lock().unwrap().as_ref().unwrap().known.get(&key).copied();
        assert_eq!(known.map(winfs::format_time).as_deref(), Some("2023-07-04 09:30"));
        *DATES.lock().unwrap() = None;
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

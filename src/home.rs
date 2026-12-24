//! The files on the Home page: favorites, and what was opened lately. Windows
//! keeps both lists, for its own Home page.

use std::io;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::folder::{self, Folder, LoadStats, Loaded, ViewParams};
use crate::pages::Page;
use crate::tab::folder_label;
use crate::winfs::{self, RawEntry};

/// Files on a computer that is off are left out after this.
const PATIENCE: Duration = Duration::from_secs(4);

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Recent {
    pub path: PathBuf,
    /// When it was last opened, 0 if that is not known.
    pub opened: u64,
    pub favorite: bool,
}

/// Tests never look at what was opened on this PC.
#[cfg(test)]
pub static TEST_FILES: std::sync::Mutex<Vec<Recent>> = std::sync::Mutex::new(Vec::new());

fn from_windows() -> io::Result<Vec<Recent>> {
    #[cfg(test)]
    return Ok(TEST_FILES.lock().unwrap().clone());
    #[cfg(not(test))]
    crate::places::recent_files().map_err(io::Error::other)
}

/// Its size and date, unless it is gone.
fn look_at(path: &Path) -> Option<RawEntry> {
    let data = std::fs::metadata(winfs::long_path(path)).ok()?;
    Some(RawEntry {
        name: folder_label(path),
        size: data.len(),
        modified: data.last_write_time(),
        attrs: data.file_attributes(),
    })
}

/// `own` are the favorites of FastFiles.
pub fn load(own: Vec<PathBuf>, params: &ViewParams, mut on_partial: impl FnMut(Loaded)) -> io::Result<Loaded> {
    let start = Instant::now();
    // Without the list of Windows, the own favorites are still there.
    let mut files = from_windows().unwrap_or_default();
    files.retain(|f| !winfs::is_wsl(&f.path)); // Looking at one would start Linux.
    for path in own.into_iter().filter(|p| !winfs::is_wsl(p)) {
        let key = winfs::path_key(&path);
        match files.iter_mut().find(|f| winfs::path_key(&f.path) == key) {
            Some(file) => file.favorite = true,
            None => files.push(Recent { path, opened: 0, favorite: true }),
        }
    }
    // Favorites come first, see `Folder::set_favorites`.
    files.sort_by_key(|f| !f.favorite);

    // Each drive and server on its own thread, since any of them can be asleep.
    let mut roots: Vec<(String, Vec<usize>)> = Vec::new();
    for (i, file) in files.iter().enumerate() {
        let root = winfs::trail(&file.path).first().map(|root| winfs::path_key(root)).unwrap_or_default();
        match roots.iter_mut().find(|(known, _)| *known == root) {
            Some((_, list)) => list.push(i),
            None => roots.push((root, vec![i])),
        }
    }
    let (tx, rx) = crossbeam_channel::unbounded();
    for (_, list) in roots {
        let tx = tx.clone();
        let list: Vec<(usize, PathBuf)> = list.into_iter().map(|i| (i, files[i].path.clone())).collect();
        std::thread::spawn(move || {
            let found: Vec<_> = list.into_iter().filter_map(|(i, path)| Some((i, look_at(&path)?))).collect();
            let _ = tx.send(found);
        });
    }
    drop(tx);

    let mut found: Vec<Option<RawEntry>> = vec![None; files.len()];
    let finish = |found: &[Option<RawEntry>], complete: bool| {
        let (scan, build_start) = (start.elapsed(), Instant::now());
        let there = || files.iter().zip(found).filter_map(|(file, entry)| Some((file, entry.clone()?)));
        let parent = |file: &Recent| winfs::parent(&file.path).unwrap_or_default();
        let list = there().map(|(file, entry)| (parent(file), vec![entry])).collect();
        let mut folder = Folder::collect(Page::Home.path(), list);
        folder.set_dates(there().map(|(file, _)| file.opened));
        folder.set_favorites(there().filter(|(file, _)| file.favorite).count());
        let view_start = Instant::now();
        let view = folder::compute_view(&folder, params);
        let stats = LoadStats { scan, build: view_start - build_start, view: view_start.elapsed() };
        Loaded { folder: Arc::new(folder), view, stats, complete }
    };
    while let Some(left) = PATIENCE.checked_sub(start.elapsed()) {
        let Ok(some) = rx.recv_timeout(left) else { break };
        for (i, entry) in some {
            found[i] = Some(entry);
        }
        on_partial(finish(&found, false));
    }
    Ok(finish(&found, true))
}

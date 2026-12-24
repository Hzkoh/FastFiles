//! Searching a folder and everything inside it, by name. What is found shows up
//! while the search is still running.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{RecvTimeoutError, Sender};

use crate::folder::{self, Filter, Folder, LoadStats, Loaded, ViewParams};
use crate::winfs::{self, ATTR_DIRECTORY, RawEntry};

/// More results than anybody reads. The search ends here.
pub const MOST: usize = 100_000;
/// A location that says nothing for this long is given up on.
const SILENCE: Duration = Duration::from_secs(15);

/// A running or finished search, as the tab sees it.
#[derive(Clone, Default)]
pub struct Search {
    /// Ends the search and keeps what was found.
    pub stop: Arc<AtomicBool>,
    /// Folders that were looked through so far.
    pub looked: Arc<AtomicUsize>,
}

type Batch = (PathBuf, Vec<RawEntry>);

#[derive(Default)]
struct Queue {
    waiting: Vec<PathBuf>,
    /// Threads that are looking through a folder, and may find more of them.
    busy: usize,
}

struct Walk {
    queue: Mutex<Queue>,
    wake: Condvar,
    filter: Filter,
    show_hidden: bool,
    cancel: Arc<AtomicBool>,
    search: Search,
}

impl Walk {
    fn over(&self) -> bool {
        self.cancel.load(Ordering::Relaxed) || self.search.stop.load(Ordering::Relaxed)
    }

    /// Looks through one folder. Returns the folders inside it.
    fn look(&self, dir: &Path, tx: &Sender<Batch>) -> io::Result<Vec<PathBuf>> {
        let mut entries = winfs::scan(dir, &self.cancel, |_| ())?;
        let mut inside = Vec::new();
        entries.retain(|entry| {
            if !self.show_hidden && folder::is_hidden(&entry.name, entry.attrs) {
                return false;
            }
            if entry.attrs & ATTR_DIRECTORY != 0 {
                let path = dir.join(&entry.name);
                if !winfs::is_link(&path, entry.attrs) {
                    inside.push(path);
                }
            }
            self.filter.matches(&entry.name.to_lowercase())
        });
        if !entries.is_empty() {
            let _ = tx.send((dir.to_path_buf(), entries));
        }
        Ok(inside)
    }

    fn work(&self, tx: &Sender<Batch>) {
        winfs::lower_thread_priority();
        loop {
            let dir = {
                let mut queue = self.queue.lock().unwrap();
                loop {
                    if self.over() || queue.waiting.is_empty() && queue.busy == 0 {
                        self.wake.notify_all();
                        return;
                    }
                    if let Some(dir) = queue.waiting.pop() {
                        queue.busy += 1;
                        break dir;
                    }
                    queue = self.wake.wait(queue).unwrap();
                }
            };
            // Folders without permission are skipped.
            let inside = self.look(&dir, tx).unwrap_or_default();
            self.search.looked.fetch_add(1, Ordering::Relaxed);
            let mut queue = self.queue.lock().unwrap();
            queue.waiting.extend(inside);
            queue.busy -= 1;
            self.wake.notify_all();
        }
    }
}

pub fn load(
    root: &Path,
    params: &ViewParams,
    cancel: &Arc<AtomicBool>,
    search: &Search,
    mut on_partial: impl FnMut(Loaded),
) -> io::Result<Loaded> {
    let start = Instant::now();
    let finish = |found: Vec<Batch>, complete: bool| {
        let (scan, build_start) = (start.elapsed(), Instant::now());
        let folder = Folder::collect(root.to_path_buf(), found);
        let view_start = Instant::now();
        let view = folder::compute_view(&folder, params);
        let stats = LoadStats { scan, build: view_start - build_start, view: view_start.elapsed() };
        Loaded { folder: Arc::new(folder), view, stats, complete }
    };

    let (tx, rx) = crossbeam_channel::unbounded();
    let walk = Arc::new(Walk {
        queue: Mutex::default(),
        wake: Condvar::new(),
        filter: Filter::new(&params.filter),
        show_hidden: params.show_hidden,
        cancel: cancel.clone(),
        search: search.clone(),
    });
    // The first folder alone, to report when it cannot be opened at all.
    let first = walk.look(root, &tx)?;
    search.looked.fetch_add(1, Ordering::Relaxed);
    walk.queue.lock().unwrap().waiting = first;
    // Several folders at once: disks answer faster when they can plan ahead.
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    for _ in 0..(cores / 2).clamp(2, 8) {
        let (walk, tx) = (walk.clone(), tx.clone());
        std::thread::spawn(move || walk.work(&tx));
    }
    drop(tx);

    let mut found: Vec<Batch> = Vec::new();
    let (mut count, mut shown) = (0, 0);
    let mut next = Duration::from_millis(100);
    let mut progress = (0, Instant::now());
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(batch) => {
                count += batch.1.len();
                found.push(batch);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let looked = search.looked.load(Ordering::Relaxed);
        if looked != progress.0 {
            progress = (looked, Instant::now());
        }
        if count >= MOST || progress.1.elapsed() > SILENCE || search.stop.load(Ordering::Relaxed) {
            search.stop.store(true, Ordering::Relaxed);
            walk.wake.notify_all();
            break;
        }
        if count > shown && start.elapsed() >= next {
            shown = count;
            let since = Instant::now();
            on_partial(finish(found.clone(), false));
            // Four times a second, but never busy with this for most of the time.
            next = start.elapsed() + (since.elapsed() * 4).max(Duration::from_millis(250));
        }
    }
    Ok(finish(found, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(loaded: &Loaded) -> Vec<String> {
        let folder = &loaded.folder;
        let path = |id: &u32| folder.path_of(folder.entry(*id));
        let mut names: Vec<String> = loaded
            .view
            .order
            .iter()
            .map(|id| path(id).strip_prefix(&folder.path).unwrap().to_string_lossy().replace('\\', "/"))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn finds_files_and_folders_at_any_depth() {
        let dir = std::env::temp_dir().join(format!("fastfiles-search-{}", std::process::id()));
        // Deeper than the 260 characters that old programs can handle.
        let deep = (0..12).fold(PathBuf::from("a"), |p, i| p.join(format!("a folder with a long name {i:02}")));
        for sub in [r"a\Report old", r"b\.secret", "c"].map(PathBuf::from).iter().chain([&deep]) {
            std::fs::create_dir_all(winfs::long_path(&dir.join(sub))).unwrap();
        }
        let deep_file = deep.join("report deep.txt");
        assert!(dir.join(&deep_file).as_os_str().len() > 300);
        for file in ["report.txt", "a/other.txt", "b/.secret/report.txt", "c/my REPORT 2.pdf"] {
            std::fs::write(dir.join(file), "x").unwrap();
        }
        std::fs::write(winfs::long_path(&dir.join(&deep_file)), "x").unwrap();

        let search = |text: &str, show_hidden| {
            let params = ViewParams { filter: text.into(), show_hidden, ..Default::default() };
            let search = Search::default();
            let found = names(&load(&dir, &params, &Arc::default(), &search, |_| ()).unwrap());
            (found, search.looked.load(Ordering::Relaxed))
        };
        let deep_name = deep_file.to_string_lossy().replace('\\', "/");
        let (found, looked) = search("report", false);
        assert_eq!(found, ["a/Report old", &deep_name, "c/my REPORT 2.pdf", "report.txt"]);
        assert_eq!(looked, 17);
        assert!(search("report", true).0.contains(&"b/.secret/report.txt".into()));
        assert_eq!(search("*.pdf", false).0, ["c/my REPORT 2.pdf"]);
        assert!(search("nothing like this", false).0.is_empty());

        let gone = load(&dir.join("gone"), &ViewParams::default(), &Arc::default(), &Search::default(), |_| ());
        assert!(gone.is_err());
        // Stopped before it began: no more folders are opened.
        let search = Search::default();
        search.stop.store(true, Ordering::Relaxed);
        let params = ViewParams { filter: "report".into(), ..Default::default() };
        let found = load(&dir, &params, &Arc::default(), &search, |_| ()).unwrap();
        assert_eq!((names(&found), found.complete), (vec!["report.txt".into()], true));
        std::fs::remove_dir_all(winfs::long_path(&dir)).unwrap();
    }
}

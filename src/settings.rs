//! What FastFiles remembers between runs, kept in its own file under AppData.
//! Nothing here changes any Windows setting.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::folder::GroupBy;
use crate::tab::Look;
use crate::window::Placement;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Folders pinned inside FastFiles.
    pub pins: Vec<PathBuf>,
    /// Windows pins that were unpinned inside FastFiles.
    pub unpinned: Vec<PathBuf>,
    /// Sidebar sections that are closed.
    pub collapsed: Vec<String>,
    pub sidebar_width: f32,
    /// Open the sidebar down to the current folder.
    pub follow: bool,
    pub yellow_folders: bool,
    /// The icons of Windows and its programs for files, not those of FastFiles.
    pub app_icons: bool,
    /// Whether the sidebar and the details pane are shown.
    pub sidebar: bool,
    pub details: bool,
    /// Files that are favorites inside FastFiles.
    pub favorites: Vec<PathBuf>,
    /// Sorting, groups and list or grid: for each kind of folder.
    pub folders: Look,
    pub downloads: Look,
    pub gallery: Look,
    pub home: Look,
    pub show_hidden: bool,
    pub sequences: bool,
    /// Width of an item in the grid.
    pub tile: f32,
    /// How the window was left.
    pub window: Option<Placement>,
    pub tabs: Vec<PathBuf>,
    pub active_tab: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            pins: Vec::new(),
            unpinned: Vec::new(),
            collapsed: Vec::new(),
            sidebar_width: 240.0,
            follow: false,
            yellow_folders: false,
            app_icons: true,
            sidebar: true,
            details: true,
            favorites: Vec::new(),
            folders: Look::FOLDERS,
            downloads: Look::DOWNLOADS,
            gallery: Look::GALLERY,
            home: Look::HOME,
            show_hidden: false,
            sequences: true,
            tile: 150.0,
            window: None,
            tabs: Vec::new(),
            active_tab: 0,
        }
    }
}

pub fn default_file() -> Option<PathBuf> {
    // Set by Windows for every program, and follows a moved AppData folder.
    Some(PathBuf::from(std::env::var_os("APPDATA")?).join("FastFiles").join("settings.json"))
}

/// The settings together with the file they are saved in.
pub struct Store {
    file: Option<PathBuf>,
    pub data: Settings,
    /// The newest text that is not on disk yet.
    waiting: Arc<Mutex<Option<String>>>,
    /// Held while writing, so writes never overlap.
    writing: Arc<Mutex<()>>,
    /// Something changed that is not worth a save of its own.
    changed: Option<Instant>,
}

impl Store {
    pub fn open(file: Option<PathBuf>) -> Self {
        let data = file.as_deref().map(read).unwrap_or_default();
        Self { file, data, waiting: Arc::default(), writing: Arc::default(), changed: None }
    }

    /// From now on nothing is written any more.
    pub fn forget(&mut self) {
        self.file = None;
    }

    /// Saves soon, together with what else changes until then.
    pub fn save_later(&mut self) {
        self.changed.get_or_insert_with(Instant::now);
    }

    /// Does what `save_later` promised. Returns how long it still wants to wait.
    pub fn save_if_due(&mut self) -> Option<Duration> {
        const WAIT: Duration = Duration::from_secs(2);
        let left = WAIT.saturating_sub(self.changed?.elapsed());
        if left.is_zero() {
            self.save();
            return None;
        }
        Some(left)
    }

    /// Saves in the background.
    pub fn save(&mut self) {
        self.changed = None;
        let Some(file) = self.file.clone() else { return };
        let Ok(text) = serde_json::to_string_pretty(&self.data) else { return };
        *self.waiting.lock().unwrap() = Some(text);
        let (waiting, writing) = (self.waiting.clone(), self.writing.clone());
        std::thread::spawn(move || flush(&file, &waiting, &writing));
    }
}

impl Drop for Store {
    /// Finishes a save that was still waiting when the window closed.
    fn drop(&mut self) {
        if self.changed.is_some() {
            self.save();
        }
        if let Some(file) = &self.file {
            flush(file, &self.waiting, &self.writing);
        }
    }
}

fn flush(file: &Path, waiting: &Mutex<Option<String>>, writing: &Mutex<()>) {
    let _guard = writing.lock().unwrap();
    let Some(text) = waiting.lock().unwrap().take() else { return };
    // Write next to it and swap, so a crash never leaves half a file.
    let new = file.with_extension("new");
    let result = std::fs::create_dir_all(file.parent().unwrap_or(file))
        .and_then(|()| std::fs::write(&new, text))
        .and_then(|()| std::fs::rename(&new, file));
    if let Err(error) = result {
        eprintln!("Could not save settings: {error}");
    }
}

fn read(file: &Path) -> Settings {
    let Ok(text) = std::fs::read_to_string(file) else { return Settings::default() };
    serde_json::from_str(&text).map(|settings| with_old_names(settings, &text)).unwrap_or_else(|_| {
        // Keep the damaged file for a look instead of overwriting it.
        let _ = std::fs::rename(file, file.with_extension("damaged"));
        Settings::default()
    })
}

/// The first versions only remembered the groups, under these names.
fn with_old_names(mut settings: Settings, text: &str) -> Settings {
    #[derive(Deserialize)]
    struct Old {
        group_downloads: Option<GroupBy>,
        group_folders: Option<GroupBy>,
    }
    if let Ok(old) = serde_json::from_str::<Old>(text) {
        settings.downloads.group = old.group_downloads.unwrap_or(settings.downloads.group);
        settings.folders.group = old.group_folders.unwrap_or(settings.folders.group);
    }
    settings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_loads_and_survives_damage() {
        let dir = std::env::temp_dir().join(format!("fastfiles-settings-{}", std::process::id()));
        let file = dir.join("sub").join("settings.json");
        let mut store = Store::open(Some(file.clone()));
        assert_eq!(store.data, Settings::default());
        for n in 0..20 {
            store.data.pins = vec![PathBuf::from(format!("C:\\{n}"))];
            store.save();
        }
        drop(store);
        assert_eq!(Store::open(Some(file.clone())).data.pins, [PathBuf::from("C:\\19")]);

        // Unknown and missing fields are fine, so old and new versions can share the file.
        std::fs::write(&file, r#"{"follow": true, "from the future": 1}"#).unwrap();
        assert!(Store::open(Some(file.clone())).data.follow);

        std::fs::write(&file, r#"{"group_downloads": "None", "group_folders": "Month"}"#).unwrap();
        let old = Store::open(Some(file.clone())).data.clone();
        assert_eq!((old.downloads.group, old.folders.group), (GroupBy::None, GroupBy::Month));

        // What waits for a later save is not lost when the app closes first.
        let mut store = Store::open(Some(file.clone()));
        store.data.tile = 99.0;
        store.save_later();
        assert!(store.save_if_due().is_some());
        drop(store);
        assert_eq!(Store::open(Some(file.clone())).data.tile, 99.0);

        std::fs::write(&file, "{ broken").unwrap();
        assert_eq!(Store::open(Some(file.clone())).data, Settings::default());
        assert!(file.with_extension("damaged").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

//! What FastFiles remembers between runs, kept in its own file under AppData.
//! Nothing here changes any Windows setting.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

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
    /// Real black instead of dark gray, for OLED screens.
    pub black: bool,
    /// The icons of Windows and its programs for files, not those of FastFiles.
    pub app_icons: bool,
    /// Photos and image sequences open in FastFiles, not in their default program.
    pub open_photos: bool,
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
    /// Frames per second when a sequence is played.
    pub fps: u32,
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
            black: false,
            app_icons: true,
            open_photos: true,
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
            fps: 24,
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

/// What was in the file when this window had written this often.
pub struct Saved {
    settings: Settings,
    writes: u32,
}

/// The settings together with the file they are saved in.
pub struct Store {
    file: Option<PathBuf>,
    pub data: Settings,
    /// The newest text that is not on disk yet.
    waiting: Arc<Mutex<Option<String>>>,
    /// What was last read or written. What still is the same was not changed in this
    /// window. Held while writing, so writes never overlap.
    base: Arc<Mutex<Map<String, Value>>>,
    /// How often this window has written.
    writes: Arc<AtomicU32>,
    /// Something changed that is not worth a save of its own.
    changed: Option<Instant>,
}

impl Store {
    pub fn open(file: Option<PathBuf>) -> Self {
        let data = file.as_deref().map(read).unwrap_or_default();
        let base = Arc::new(Mutex::new(fields(&data)));
        Self { file, data, waiting: Arc::default(), base, writes: Arc::default(), changed: None }
    }

    pub fn file(&self) -> Option<&Path> {
        self.file.as_deref()
    }

    /// Reads in the background what is saved now, for `adopt`.
    pub fn look(&self, send: impl FnOnce(Saved) + Send + 'static) {
        let Some(file) = self.file.clone() else { return };
        let (base, writes) = (self.base.clone(), self.writes.clone());
        std::thread::spawn(move || {
            let _guard = base.lock().unwrap();
            if let Some(settings) = peek(&file) {
                send(Saved { settings, writes: writes.load(Ordering::Relaxed) });
            }
        });
    }

    /// Takes over what another window has saved, except what was changed here as
    /// well. Returns whether that is anything.
    pub fn adopt(&mut self, saved: &Saved) -> bool {
        // Each window has its own of these.
        const OWN: [&str; 4] = ["window", "tabs", "active_tab", "sidebar_width"];
        // Rather later than waiting for the disk here.
        let Ok(mut base) = self.base.try_lock() else { return false };
        if saved.writes != self.writes.load(Ordering::Relaxed) {
            return false;
        }
        let mut ours = fields(&self.data);
        let mut any = false;
        for (name, theirs) in fields(&saved.settings) {
            let unchanged = ours.get(&name) == base.get(&name);
            if unchanged && !OWN.contains(&name.as_str()) && ours.get(&name) != Some(&theirs) {
                base.insert(name.clone(), theirs.clone());
                ours.insert(name, theirs);
                any = true;
            }
        }
        if any && let Ok(data) = serde_json::from_value(Value::Object(ours)) {
            self.data = data;
        }
        any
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
        let (waiting, base, writes) = (self.waiting.clone(), self.base.clone(), self.writes.clone());
        std::thread::spawn(move || flush(&file, &waiting, &base, &writes));
    }
}

impl Drop for Store {
    /// Finishes a save that was still waiting when the window closed.
    fn drop(&mut self) {
        if self.changed.is_some() {
            self.save();
        }
        if let Some(file) = &self.file {
            flush(file, &self.waiting, &self.base, &self.writes);
        }
    }
}

/// Through text, so that numbers look the same as those from a file.
fn fields(settings: &Settings) -> Map<String, Value> {
    serde_json::to_string(settings).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
}

fn flush(file: &Path, waiting: &Mutex<Option<String>>, base: &Mutex<Map<String, Value>>, writes: &AtomicU32) {
    let mut base = base.lock().unwrap();
    let Some(mut text) = waiting.lock().unwrap().take() else { return };
    let ours: Map<String, Value> = serde_json::from_str(&text).unwrap_or_default();
    // Another window may have saved something in the meantime.
    if let Some(saved) = peek(file) {
        let mut merged = ours.clone();
        for (name, theirs) in fields(&saved) {
            if ours.get(&name) == base.get(&name) {
                merged.insert(name, theirs);
            }
        }
        text = serde_json::to_string_pretty(&merged).unwrap_or(text);
    }
    *base = ours;
    writes.fetch_add(1, Ordering::Relaxed);
    // Write next to it and swap, so a crash never leaves half a file.
    let new = file.with_extension("new");
    let result = std::fs::create_dir_all(file.parent().unwrap_or(file))
        .and_then(|()| std::fs::write(&new, text))
        .and_then(|()| std::fs::rename(&new, file));
    if let Err(error) = result {
        eprintln!("Could not save settings: {error}");
    }
}

/// What is in the file now. `None` if it is missing or damaged.
fn peek(file: &Path) -> Option<Settings> {
    let text = std::fs::read_to_string(file).ok()?;
    serde_json::from_str(&text).map(|settings| with_old_names(settings, &text)).ok()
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

        // Two windows at the same time.
        let (mut one, mut two) = (Store::open(Some(file.clone())), Store::open(Some(file.clone())));
        let pin = vec![PathBuf::from("C:\\pinned")];
        one.data.pins = pin.clone();
        one.save();
        one.data.tabs = vec![PathBuf::from("C:\\one")];
        drop(one);
        two.data.yellow_folders = true;
        two.data.tabs = vec![PathBuf::from("C:\\two")];
        let saved = Saved { settings: peek(&file).unwrap(), writes: 0 };
        assert!(two.adopt(&saved) && !two.adopt(&saved));
        assert_eq!((&two.data.pins, two.data.yellow_folders), (&pin, true));
        assert_eq!(two.data.tabs, [PathBuf::from("C:\\two")]);
        two.save();
        two.base.lock().unwrap().clear();
        while two.writes.load(Ordering::Relaxed) == 0 {
            std::thread::yield_now();
        }
        // Read before the last save, so out of date.
        assert!(!two.adopt(&saved));
        drop(two);
        // Also without looking at the file first.
        let mut late = Store::open(Some(file.clone()));
        let mut other = Store::open(Some(file.clone()));
        other.data.favorites = pin.clone();
        other.save();
        drop(other);
        late.data.black = true;
        late.save();
        drop(late);
        let both = peek(&file).unwrap();
        assert_eq!((both.pins, both.favorites, both.black, both.yellow_folders), (pin.clone(), pin, true, true));

        std::fs::write(&file, "{ broken").unwrap();
        assert_eq!(Store::open(Some(file.clone())).data, Settings::default());
        assert!(file.with_extension("damaged").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

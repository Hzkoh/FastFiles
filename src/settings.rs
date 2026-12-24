//! What FastFiles remembers between runs, kept in its own file under AppData.
//! Nothing here changes any Windows setting.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::folder::GroupBy;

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
    /// Headings between the items: in Downloads, and in all other folders.
    pub group_downloads: GroupBy,
    pub group_folders: GroupBy,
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
            // Like Windows.
            group_downloads: GroupBy::Date,
            group_folders: GroupBy::None,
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
}

impl Store {
    pub fn open(file: Option<PathBuf>) -> Self {
        let data = file.as_deref().map(read).unwrap_or_default();
        Self { file, data, waiting: Arc::default(), writing: Arc::default() }
    }

    /// Saves in the background.
    pub fn save(&self) {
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
    serde_json::from_str(&text).unwrap_or_else(|_| {
        // Keep the damaged file for a look instead of overwriting it.
        let _ = std::fs::rename(file, file.with_extension("damaged"));
        Settings::default()
    })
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

        std::fs::write(&file, "{ broken").unwrap();
        assert_eq!(Store::open(Some(file.clone())).data, Settings::default());
        assert!(file.with_extension("damaged").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

//! One tab: its folder, history, and the background jobs that belong to it.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use crate::app::{Env, Msg};
use crate::folder::{self, Folder, ItemId, LoadStats, Loaded, ViewParams};
use crate::pages::Page;
use crate::winfs;

/// Whether the folder needs a user name and password.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Login {
    No,
    /// Access was denied. Another account may help.
    Offer,
    Needed,
    /// The Windows login window is open.
    Waiting,
}

pub struct Tab {
    pub id: u64,
    pub path: PathBuf,
    history: Vec<PathBuf>,
    at: usize,

    pub folder: Arc<Folder>,
    /// Visible rows, sorted and filtered.
    pub order: Vec<ItemId>,
    pub params: ViewParams,
    pub selected: Option<ItemId>,
    pub scroll_to_selected: bool,
    /// Select this item once the folder has loaded.
    select_name: Option<String>,

    pub loading: bool,
    pub started: Instant,
    pub error: Option<String>,
    pub login: Login,
    /// The login window opens by itself only once per visit.
    pub login_asked: bool,
    /// The selected device on the Network and This PC pages.
    pub device: Option<String>,
    pub stats: Option<LoadStats>,
    /// Numbers the loads, so late answers from an earlier folder are ignored.
    load_gen: u64,
    load_params: ViewParams,
    cancel: Arc<AtomicBool>,
    view_gen: u64,
    shown_view: u64,
    latest_view: Arc<AtomicU64>,

    pub grid: bool,
    /// Items per row in the last drawn frame, for the arrow keys.
    pub columns: usize,
    /// Rows that fit on screen in the last drawn frame, for Page Up/Down.
    pub page: usize,
    /// Set by the benchmark to scroll without a mouse.
    pub force_scroll: Option<f32>,
}

/// Frees big folders off the UI thread.
fn drop_later<T: Send + 'static>(value: T) {
    rayon::spawn(move || drop(value));
}

impl Tab {
    pub fn new(id: u64, path: PathBuf, env: &Env) -> Self {
        let mut tab = Self {
            id,
            path: path.clone(),
            history: vec![path],
            at: 0,
            folder: Arc::default(),
            order: Vec::new(),
            params: ViewParams::default(),
            selected: None,
            scroll_to_selected: false,
            select_name: None,
            loading: false,
            started: Instant::now(),
            error: None,
            login: Login::No,
            login_asked: false,
            device: None,
            stats: None,
            load_gen: 0,
            load_params: ViewParams::default(),
            cancel: Arc::default(),
            view_gen: 0,
            shown_view: 0,
            latest_view: Arc::default(),
            grid: false,
            columns: 1,
            page: 1,
            force_scroll: None,
        };
        tab.start_load(env);
        tab
    }

    #[cfg(test)]
    pub fn load_number(&self) -> u64 {
        self.load_gen
    }

    pub fn title(&self) -> String {
        folder_label(&self.path)
    }

    pub fn can_go_back(&self) -> bool {
        self.at > 0
    }

    pub fn can_go_forward(&self) -> bool {
        self.at + 1 < self.history.len()
    }

    pub fn navigate(&mut self, path: PathBuf, env: &Env) {
        if path == self.path {
            return self.refresh(env);
        }
        self.history.truncate(self.at + 1);
        self.history.push(path);
        self.at += 1;
        self.open_current(env);
    }

    pub fn back(&mut self, env: &Env) {
        if self.can_go_back() {
            self.at -= 1;
            self.open_current(env);
        }
    }

    pub fn forward(&mut self, env: &Env) {
        if self.can_go_forward() {
            self.at += 1;
            self.open_current(env);
        }
    }

    pub fn up(&mut self, env: &Env) {
        let above = || Page::above(&self.path).map(Page::path);
        if let Some(parent) = winfs::parent(&self.path).or_else(above) {
            self.navigate(parent, env);
        }
    }

    fn open_current(&mut self, env: &Env) {
        let target = self.history[self.at].clone();
        // Coming out of a subfolder: select it, so you see where you were.
        let above = winfs::path_key(&target);
        self.select_name = winfs::trail(&self.path)
            .windows(2)
            .find(|pair| winfs::path_key(&pair[0]) == above)
            .map(|pair| folder_label(&pair[1]));
        self.path = target;
        self.login_asked = false;
        self.device = None;
        self.params.filter.clear();
        self.selected = None;
        self.stats = None;
        self.order = Vec::new();
        drop_later(std::mem::take(&mut self.folder));
        self.start_load(env);
    }

    /// Reloads, showing the old contents until the new ones are ready.
    pub fn refresh(&mut self, env: &Env) {
        self.select_name = self.selected.map(|id| self.folder.entry(id).name.clone());
        self.start_load(env);
    }

    fn start_load(&mut self, env: &Env) {
        self.cancel.store(true, Ordering::Relaxed);
        self.cancel = Arc::default();
        self.load_gen += 1;
        self.loading = true;
        self.error = None;
        self.login = Login::No;
        self.started = Instant::now();
        if Page::of(&self.path).is_some() {
            // Pages fill themselves.
            self.loading = false;
            return;
        }
        self.load_params = self.params.clone();

        // One thread per load: a dead network share can block for a minute, and
        // must not hold up other folders.
        let (tab, load_gen) = (self.id, self.load_gen);
        let (path, params) = (self.path.clone(), self.params.clone());
        let (cancel, env) = (self.cancel.clone(), env.clone());
        std::thread::spawn(move || {
            let result = folder::load(&path, &params, &cancel, |partial| {
                env.send(Msg::Folder { tab, load_gen, result: Ok(partial) });
            });
            if !cancel.load(Ordering::Relaxed) {
                env.send(Msg::Folder { tab, load_gen, result });
            }
        });
    }

    pub fn on_loaded(&mut self, load_gen: u64, result: io::Result<Loaded>, env: &Env) {
        if load_gen != self.load_gen {
            return drop_later(result);
        }
        match result {
            Err(error) => {
                self.loading = false;
                self.error = Some(describe(&error));
                self.login = login_for(&error, &self.path);
                self.order = Vec::new();
                self.selected = None;
                drop_later(std::mem::take(&mut self.folder));
            }
            Ok(loaded) => {
                let first = self.stats.is_none();
                let keep = match self.selected {
                    Some(id) => Some(self.folder.entry(id).name.clone()),
                    None => self.select_name.clone(),
                };
                drop_later(std::mem::replace(&mut self.folder, loaded.folder));
                self.order = loaded.order;
                self.stats = Some(loaded.stats);
                self.selected = keep.and_then(|name| self.folder.find(&name));
                self.scroll_to_selected |= first && self.selected.is_some();
                if loaded.complete {
                    self.loading = false;
                    self.select_name = None;
                }
                // Row numbers from older view jobs refer to the previous folder.
                self.view_gen += 1;
                self.shown_view = self.view_gen;
                if self.params != self.load_params {
                    self.update_view(env);
                }
            }
        }
    }

    /// Sorts and filters again in the background after `params` changed.
    pub fn update_view(&mut self, env: &Env) {
        self.view_gen += 1;
        let (tab, view_gen) = (self.id, self.view_gen);
        self.latest_view.store(view_gen, Ordering::Relaxed);
        let (folder, params) = (self.folder.clone(), self.params.clone());
        let (latest, env) = (self.latest_view.clone(), env.clone());
        rayon::spawn(move || {
            // Skip work that a newer keystroke has already replaced.
            if latest.load(Ordering::Relaxed) == view_gen {
                let order = folder::compute_view(&folder, &params);
                env.send(Msg::View { tab, view_gen, order });
            }
        });
    }

    pub fn on_view(&mut self, view_gen: u64, order: Vec<ItemId>) {
        if view_gen == self.view_gen {
            self.order = order;
            self.shown_view = view_gen;
        }
    }

    /// True until the result of the last `update_view` has arrived.
    pub fn view_pending(&self) -> bool {
        self.shown_view != self.view_gen
    }

    /// Moves the selection by `delta` rows in the current order.
    pub fn move_selection(&mut self, delta: isize) {
        if self.order.is_empty() {
            return;
        }
        let last = self.order.len() - 1;
        let now = self.selected.and_then(|id| self.order.iter().position(|&o| o == id));
        let next = match now {
            Some(now) => now.saturating_add_signed(delta).min(last),
            None if delta == isize::MAX => last,
            None => 0,
        };
        self.selected = Some(self.order[next]);
        self.scroll_to_selected = true;
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        drop_later(std::mem::take(&mut self.folder));
    }
}

/// The last part of a path: a folder, drive, share or server name.
pub fn folder_label(path: &Path) -> String {
    if let Some(page) = Page::of(path) {
        return page.title().into();
    }
    let text = path.to_string_lossy();
    let text = text.trim_end_matches('\\');
    text.rsplit('\\').next().unwrap_or(text).to_owned()
}

fn login_for(error: &io::Error, path: &Path) -> Login {
    match error.raw_os_error() {
        Some(code) if winfs::needs_login(code as u32) => Login::Needed,
        // Shares have their own permissions. Below them, another login is no help.
        Some(5) if winfs::is_network(path) && winfs::trail(path).len() <= 2 => Login::Offer,
        _ => Login::No,
    }
}

pub fn describe(error: &io::Error) -> String {
    match error.raw_os_error() {
        Some(2 | 3) => "This folder does not exist.".into(),
        Some(5) => "You don't have permission to open this folder.".into(),
        Some(21) => "There is no disk in this drive.".into(),
        Some(1219) => "Windows is already connected to this computer with another user name.".into(),
        Some(code) if winfs::needs_login(code as u32) => "Needs a user name and password".into(),
        Some(code) if winfs::is_offline_error(code as u32) => "Offline".into(),
        Some(267) => "This is a file, not a folder.".into(),
        _ => error.to_string(),
    }
}

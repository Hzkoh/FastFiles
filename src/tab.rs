//! One tab: its folder, history, and the background jobs that belong to it.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::app::{Env, Msg};
use crate::folder::{self, Folder, Group, GroupBy, ItemId, LoadStats, Loaded, SortBy, View, ViewParams};
use crate::pages::Page;
use crate::search::{self, Search};
use crate::{gallery, home, winfs};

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

/// Kinds of folders that are shown in their own way.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Place {
    Folder,
    Downloads,
    Gallery,
    Home,
}

/// Sorting, groups, and list or grid. Remembered for each `Place`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Look {
    pub sort: SortBy,
    pub descending: bool,
    pub group: GroupBy,
    pub grid: bool,
}

impl Look {
    pub const FOLDERS: Self = Self { sort: SortBy::Name, descending: false, group: GroupBy::None, grid: false };
    /// The newest on top, like Windows.
    pub const DOWNLOADS: Self = Self { sort: SortBy::Modified, descending: true, group: GroupBy::Date, grid: false };
    pub const GALLERY: Self = Self { sort: SortBy::Modified, descending: true, group: GroupBy::Month, grid: true };
    pub const HOME: Self = Self { sort: SortBy::Modified, descending: true, group: GroupBy::Home, grid: false };
}

/// How new tabs show things. Shared, so that a choice also counts for later tabs.
#[derive(Clone, Debug)]
pub struct Defaults {
    /// As a path key.
    pub downloads: Option<String>,
    /// In the order of `Place`.
    pub looks: [Look; 4],
    /// Files that are favorites inside FastFiles.
    pub favorites: Vec<PathBuf>,
    pub show_hidden: bool,
    pub sequences: bool,
}

/// A name that is being changed in the list.
pub struct Rename {
    pub id: ItemId,
    pub file: PathBuf,
    pub text: String,
    /// Take the keyboard in the next frame.
    pub focus: bool,
    pub problem: Option<&'static str>,
}

pub struct Tab {
    pub id: u64,
    pub path: PathBuf,
    history: Vec<PathBuf>,
    at: usize,

    pub folder: Arc<Folder>,
    /// Visible rows, sorted and filtered.
    pub order: Vec<ItemId>,
    /// Headings between the rows, such as months.
    pub groups: Vec<Group>,
    pub params: ViewParams,
    /// Where the keyboard is. Usually also selected.
    pub cursor: Option<ItemId>,
    /// Change this only through the methods below.
    selection: HashSet<ItemId>,
    selected_size: u64,
    selected_folder: bool,
    selected_sequence: bool,
    /// Where a range that is selected with Shift starts.
    anchor: Option<ItemId>,
    pub scroll_to_cursor: bool,
    /// Select these items as soon as they are loaded.
    select: HashSet<String>,
    pub rename: Option<Rename>,
    /// Rename what `select` selects, for a new folder.
    pub rename_next: bool,

    pub loading: bool,
    /// Reloading: the old contents stay until everything is there.
    quiet: bool,
    /// Of the drive this folder is on.
    pub space: Option<winfs::Space>,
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
    /// The kind of folder that is open.
    pub place: Place,
    /// Of the places in the order of `Place`. That of `place` is in `params`.
    looks: [Look; 4],
    /// Subfolders are searched, or were.
    pub search: Option<Search>,
    /// Restored from the last run, and not loaded before it is looked at.
    pub asleep: bool,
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
        let mut tab = Self::asleep(id, path, env);
        tab.start_load(env);
        tab
    }

    /// A tab that loads nothing until `refresh`.
    pub fn asleep(id: u64, path: PathBuf, env: &Env) -> Self {
        let defaults = env.defaults();
        let looks = defaults.looks;
        let mut tab = Self {
            id,
            path: path.clone(),
            history: vec![path],
            at: 0,
            folder: Arc::default(),
            order: Vec::new(),
            groups: Vec::new(),
            params: ViewParams {
                show_hidden: defaults.show_hidden,
                group_sequences: defaults.sequences,
                ..ViewParams::default()
            },
            cursor: None,
            selection: HashSet::new(),
            selected_size: 0,
            selected_folder: false,
            selected_sequence: false,
            anchor: None,
            scroll_to_cursor: false,
            select: HashSet::new(),
            rename: None,
            rename_next: false,
            loading: false,
            quiet: false,
            space: None,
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
            place: Place::Folder,
            looks,
            search: None,
            asleep: true,
            columns: 1,
            page: 1,
            force_scroll: None,
        };
        tab.set_look(looks[0]);
        tab.choose_look(env);
        tab
    }

    pub fn look(&self) -> Look {
        let params = &self.params;
        Look { sort: params.sort, descending: params.descending, group: params.group, grid: self.grid }
    }

    fn set_look(&mut self, look: Look) {
        (self.params.sort, self.params.descending) = (look.sort, look.descending);
        (self.params.group, self.grid) = (look.group, look.grid);
    }

    /// The Gallery and Downloads start with the newest on top. What is changed there
    /// or in the other folders is remembered for each.
    fn choose_look(&mut self, env: &Env) {
        let place = match Page::of(&self.path) {
            Some(Page::Gallery) => Place::Gallery,
            Some(Page::Home) => Place::Home,
            _ if env.defaults().downloads == Some(winfs::path_key(&self.path)) => Place::Downloads,
            _ => Place::Folder,
        };
        if place == self.place {
            return;
        }
        self.looks[self.place as usize] = self.look();
        self.set_look(self.looks[place as usize]);
        self.place = place;
    }

    pub fn is_selected(&self, id: ItemId) -> bool {
        self.selection.contains(&id)
    }

    pub fn selected_count(&self) -> usize {
        self.selection.len()
    }

    /// Bytes in the selected files.
    pub fn selected_size(&self) -> u64 {
        self.selected_size
    }

    /// Whether folders and sequences are selected.
    pub fn selected_kinds(&self) -> (bool, bool) {
        (self.selected_folder, self.selected_sequence)
    }

    /// Opens the name of the selected item for typing.
    pub fn start_rename(&mut self) {
        let Some(id) = self.single().filter(|&id| self.folder.sequence(id).is_none()) else { return };
        let (file, text) = (self.folder.open_path(id), self.folder.entry(id).name.clone());
        self.rename = Some(Rename { id, file, text, focus: true, problem: None });
        self.scroll_to_cursor = true;
    }

    /// The selected items that are visible, from top to bottom.
    pub fn selected(&self) -> Vec<ItemId> {
        match self.selection.len() {
            0 => Vec::new(),
            _ => self.order.iter().copied().filter(|id| self.selection.contains(id)).collect(),
        }
    }

    /// The selected item, if it is exactly one.
    pub fn single(&self) -> Option<ItemId> {
        self.selection.iter().next().copied().filter(|_| self.selection.len() == 1)
    }

    fn set_selection(&mut self, selection: HashSet<ItemId>) {
        self.selected_size = selection.iter().map(|&id| self.folder.entry(id).size).sum();
        self.selected_folder = selection.iter().any(|&id| self.folder.entry(id).is_dir());
        self.selected_sequence = selection.iter().any(|&id| self.folder.sequence(id).is_some());
        self.selection = selection;
    }

    pub fn select_only(&mut self, id: ItemId) {
        self.cursor = Some(id);
        self.anchor = Some(id);
        self.set_selection(HashSet::from([id]));
    }

    /// Ctrl+click.
    pub fn toggle(&mut self, id: ItemId) {
        let mut selection = std::mem::take(&mut self.selection);
        if !selection.remove(&id) {
            selection.insert(id);
        }
        self.cursor = Some(id);
        self.anchor = Some(id);
        self.set_selection(selection);
    }

    /// Shift+click: everything from the last normal click up to this item.
    pub fn select_to(&mut self, id: ItemId) {
        let at = |id: ItemId| self.order.iter().position(|&o| o == id);
        let Some(to) = at(id) else { return };
        let from = self.anchor.and_then(at).unwrap_or(to);
        let range = &self.order[from.min(to)..=from.max(to)];
        let selection = range.iter().copied().collect();
        self.cursor = Some(id);
        self.set_selection(selection);
    }

    pub fn select_all(&mut self) {
        let all = self.order.iter().copied().collect();
        self.set_selection(all);
    }

    pub fn select_nothing(&mut self) {
        self.anchor = None;
        self.set_selection(HashSet::new());
    }

    /// Selects items by name, now or once they show up.
    pub fn select_later(&mut self, names: impl IntoIterator<Item = String>) {
        self.select = names.into_iter().collect();
        // They could be in a closed group.
        self.params.closed.clear();
    }

    fn show_view(&mut self, view: View) {
        self.order = view.order;
        self.groups = view.groups;
    }

    /// Items that match, also those in closed groups.
    pub fn count(&self) -> usize {
        if self.groups.is_empty() { self.order.len() } else { self.groups.iter().map(|g| g.count).sum() }
    }

    /// Opens or closes one group.
    pub fn toggle_group(&mut self, key: u32, env: &Env) {
        if !self.params.closed.remove(&key) {
            self.params.closed.insert(key);
        }
        self.update_view(env);
    }

    pub fn group_by(&mut self, group: GroupBy, env: &Env) {
        self.params.group = group;
        self.params.closed.clear();
        self.update_view(env);
    }

    /// What the filter hides is no longer selected, so no command can hit it.
    fn drop_invisible(&mut self) {
        let visible: HashSet<ItemId> = self.selected().into_iter().collect();
        if visible.len() < self.selection.len() {
            self.set_selection(visible);
        }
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
        self.select = winfs::trail(&self.path)
            .windows(2)
            .filter(|pair| winfs::path_key(&pair[0]) == above)
            .map(|pair| folder_label(&pair[1]))
            .collect();
        self.path = target;
        self.choose_look(env);
        self.params.closed.clear();
        self.login_asked = false;
        self.device = None;
        self.params.filter.clear();
        self.params.kind = None;
        self.search = None;
        self.rename = None;
        self.rename_next = false;
        self.quiet = false;
        self.space = None;
        self.cursor = None;
        self.select_nothing();
        self.stats = None;
        self.show_view(View::default());
        drop_later(std::mem::take(&mut self.folder));
        self.start_load(env);
    }

    /// Reloads, showing the old contents until the new ones are ready.
    pub fn refresh(&mut self, env: &Env) {
        self.quiet = !self.folder.entries.is_empty();
        self.start_load(env);
    }

    /// Also looks through all folders inside this one for the current filter.
    pub fn search_subfolders(&mut self, env: &Env) {
        if self.can_search() {
            self.search = Some(Search::default());
            self.quiet = false;
            self.start_load(env);
        }
    }

    pub fn can_search(&self) -> bool {
        Page::of(&self.path).is_none() && self.error.is_none() && !self.params.filter.trim().is_empty()
    }

    /// Ends the search and keeps what it has found.
    pub fn stop_search(&self) {
        if let Some(search) = &self.search {
            search.stop.store(true, Ordering::Relaxed);
        }
    }

    /// Whether subfolders are being searched right now.
    pub fn searching(&self) -> bool {
        self.search.is_some() && self.loading
    }

    /// Shows this item as soon as its folder is open.
    pub fn locate(&mut self, file: &Path, env: &Env) {
        let Some(dir) = winfs::parent(file) else { return };
        self.navigate(dir, env);
        self.select_later([folder_label(file)]);
    }

    fn start_load(&mut self, env: &Env) {
        self.cancel.store(true, Ordering::Relaxed);
        self.cancel = Arc::default();
        self.load_gen += 1;
        self.asleep = false;
        self.loading = true;
        self.error = None;
        self.login = Login::No;
        self.started = Instant::now();
        if Page::of_cards(&self.path).is_some() {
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
        if self.search.is_some() {
            self.search = Some(Search::default());
        }
        let search = self.search.clone();
        std::thread::spawn(move || {
            let on_partial = |partial| {
                env.send(Msg::Folder { tab, load_gen, result: Ok(partial) });
            };
            let result = match (Page::of(&path), &search) {
                (Some(Page::Gallery), _) => gallery::load(&params, &cancel, on_partial),
                (Some(_), _) => home::load(env.defaults().favorites, &params, on_partial),
                (None, Some(search)) => {
                    // More letters may follow.
                    std::thread::sleep(Duration::from_millis(150));
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    search::load(&path, &params, &cancel, search, on_partial)
                }
                (None, None) => folder::load(&path, &params, &cancel, on_partial),
            };
            if !cancel.load(Ordering::Relaxed) {
                let real = result.is_ok() && Page::of(&path).is_none();
                env.send(Msg::Folder { tab, load_gen, result });
                if real {
                    env.send(Msg::Space { tab, load_gen, space: winfs::space(&path) });
                }
            }
        });
    }

    pub fn on_loaded(&mut self, load_gen: u64, result: io::Result<Loaded>, env: &Env) {
        // While reloading, half a list would only make the items jump.
        let partial = matches!(&result, Ok(loaded) if !loaded.complete);
        if load_gen != self.load_gen || (partial && self.quiet) {
            return drop_later(result);
        }
        match result {
            Err(error) => {
                self.loading = false;
                self.error = Some(describe(&error));
                self.login = login_for(&error, &self.path);
                self.show_view(View::default());
                self.cursor = None;
                self.rename = None;
                self.select_nothing();
                drop_later(std::mem::take(&mut self.folder));
            }
            Ok(loaded) => {
                let first = self.stats.is_none();
                // Item numbers change with every load, names do not.
                let key = |id: &ItemId| self.folder.key(*id).into_owned();
                let keep: HashSet<String> = self.selection.iter().map(key).collect();
                let cursor: HashSet<String> = self.cursor.iter().map(key).collect();
                let renaming: HashSet<String> = self.rename.iter().map(|r| key(&r.id)).collect();
                drop_later(std::mem::replace(&mut self.folder, loaded.folder));
                self.show_view(loaded.view);
                self.stats = Some(loaded.stats);
                let wanted = self.folder.find(&self.select);
                if wanted.is_empty() {
                    self.cursor = self.folder.find(&cursor).into_iter().next();
                    self.anchor = self.cursor;
                    let kept = self.folder.find(&keep);
                    self.set_selection(kept);
                } else {
                    self.select.clear();
                    self.cursor = self.order.iter().copied().find(|id| wanted.contains(id));
                    self.anchor = self.cursor;
                    self.set_selection(wanted);
                    self.scroll_to_cursor = true;
                }
                if let Some(rename) = &mut self.rename {
                    match self.folder.find(&renaming).into_iter().next() {
                        Some(id) => rename.id = id,
                        None => self.rename = None,
                    }
                }
                self.drop_invisible();
                if loaded.complete && std::mem::take(&mut self.rename_next) {
                    self.start_rename();
                }
                self.scroll_to_cursor |= first && self.cursor.is_some();
                if loaded.complete {
                    self.loading = false;
                    self.select.clear();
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
        if self.search.is_some() {
            let (new, old) = (&self.params, &self.load_params);
            if new.filter.trim().is_empty() {
                // Back to the folder itself.
                self.search = None;
            }
            if new.filter != old.filter || new.show_hidden != old.show_hidden {
                self.quiet = false;
                return self.start_load(env);
            }
        }
        self.view_gen += 1;
        let (tab, view_gen) = (self.id, self.view_gen);
        self.latest_view.store(view_gen, Ordering::Relaxed);
        let (folder, params) = (self.folder.clone(), self.params.clone());
        let (latest, env) = (self.latest_view.clone(), env.clone());
        rayon::spawn(move || {
            // Skip work that a newer keystroke has already replaced.
            if latest.load(Ordering::Relaxed) == view_gen {
                let view = folder::compute_view(&folder, &params);
                env.send(Msg::View { tab, view_gen, view });
            }
        });
    }

    pub fn on_space(&mut self, load_gen: u64, space: Option<winfs::Space>) {
        if load_gen == self.load_gen {
            self.space = space;
        }
    }

    pub fn on_view(&mut self, view_gen: u64, view: View) {
        if view_gen == self.view_gen {
            self.show_view(view);
            self.drop_invisible();
            self.shown_view = view_gen;
        }
    }

    /// True until the result of the last `update_view` has arrived.
    pub fn view_pending(&self) -> bool {
        self.shown_view != self.view_gen
    }

    /// Moves the selection by `delta` items. With `extend` it grows instead.
    pub fn move_by(&mut self, delta: isize, extend: bool) {
        if self.order.is_empty() {
            return;
        }
        let last = self.order.len() - 1;
        let next = match self.cursor_row() {
            Some(now) => now.saturating_add_signed(delta).min(last),
            None if delta == isize::MAX => last,
            None => 0,
        };
        self.move_to(next, extend);
    }

    /// One row up or down in the same column, also across a heading.
    pub fn move_line(&mut self, down: bool, extend: bool) {
        let Some(now) = self.cursor_row() else { return self.move_by(0, extend) };
        let columns = self.columns.max(1);
        let starts: Vec<usize> = self.groups.iter().filter(|g| g.open).map(|g| g.start).collect();
        let group = starts.partition_point(|&start| start <= now);
        let start = if group == 0 { 0 } else { starts[group - 1] };
        let end = starts.get(group).copied().unwrap_or(self.order.len());
        let column = (now - start) % columns;
        let next = if down {
            let last_line = (end - 1 - start) / columns;
            if now + columns < end {
                now + columns
            } else if (now - start) / columns < last_line {
                end - 1
            } else {
                let next_end = starts.get(group + 1).copied().unwrap_or(self.order.len());
                if end == self.order.len() { now } else { (end + column).min(next_end - 1) }
            }
        } else if now - start >= columns {
            now - columns
        } else if group < 2 {
            now
        } else {
            let above = starts[group - 2];
            let line = (start - 1 - above) / columns;
            (above + line * columns + column).min(start - 1)
        };
        self.move_to(next, extend);
    }

    pub fn cursor_row(&self) -> Option<usize> {
        let cursor = self.cursor?;
        self.order.iter().position(|&id| id == cursor)
    }

    fn move_to(&mut self, row: usize, extend: bool) {
        if extend {
            self.select_to(self.order[row]);
        } else {
            self.select_only(self.order[row]);
        }
        self.scroll_to_cursor = true;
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

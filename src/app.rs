//! The window: tabs, toolbar, tree, status bar, and the wiring between them.

use std::io;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use eframe::egui::{
    self, Align, Event, Frame, Id, Key, Layout, Margin, Modifiers, Panel, PointerButton, RichText, Ui, vec2,
};

use crate::drag::{self, Dropped};
use crate::fileops::{self, Job, NewKind, NoBin, Outcome, Undo};
use crate::folder::{ItemId, Loaded, SortBy, View};
use crate::menu::{Ability, Command};
use crate::network::{Device, Group, Network};
use crate::pages::{self, Page, QuickAccess};
use crate::places::{self, Kind, Place, Probe, Status};
use crate::preview::{Preview, Wish};
use crate::settings::{Saved, Store};
use crate::shell::{self, Chosen, Progress, Shared, Sharing};
use crate::sidebar::{self, Sidebar, Source};
use crate::tab::{self, Defaults, Login, Look, Tab, folder_label};
use crate::thumbs::{self, Thumbs};
use crate::views::{self, Around, format_count};
use crate::window::{self, Placement, Shortcut};
use crate::{clipboard, devices, icons, search, theme, toolbar, winfs};

/// Results of background work, sent to the UI thread.
pub enum Msg {
    Folder { tab: u64, load_gen: u64, result: io::Result<Loaded> },
    View { tab: u64, view_gen: u64, view: View },
    Space { tab: u64, load_gen: u64, space: Option<winfs::Space> },
    Places { source: Source, places: Vec<Place>, done: bool },
    Probed { key: String, probe: Probe },
    KnownFolders(HashMap<String, icons::Icon>),
    DeviceSearch { done: bool },
    Device(Device),
    Media(Vec<Device>),
    /// The Windows login window was closed. An error is a Windows code.
    SignedIn { path: PathBuf, result: Result<(), u32> },
    Subfolders { path: PathBuf, result: Result<Vec<String>, String> },
    /// A drive was plugged in or removed.
    DrivesChanged,
    Notice(String),
    /// A key that egui does not report properly.
    Shortcut(Shortcut),
    /// Files are on the clipboard, which now has this number.
    Copied { count: usize, cut: Option<Vec<String>>, number: u32 },
    /// A file operation is over. `rename`: let the user name the result.
    Finished { result: Result<Outcome, String>, rename: bool },
    /// The settings as another window may have saved them.
    Settings(Box<Saved>),
    /// Something outside may have changed this folder.
    Changed(PathBuf),
    /// Files were dragged into this window, or inside it.
    Dropped(Dropped),
    /// "Rename" was chosen in the Windows menu.
    StartRename,
    Share(Shared),
    /// A file that was opened turned out to be a link to a folder.
    FollowLink { tab: u64, from: PathBuf, to: PathBuf },
}

/// What a background job needs to report back.
#[derive(Clone)]
pub struct Env {
    ctx: egui::Context,
    tx: Sender<Msg>,
    defaults: Arc<Mutex<Defaults>>,
}

impl Env {
    pub fn send(&self, msg: Msg) {
        // Fails only while the app is closing.
        let _ = self.tx.send(msg);
        self.ctx.request_repaint();
    }

    pub fn defaults(&self) -> Defaults {
        self.defaults.lock().unwrap().clone()
    }

    pub(crate) fn change_defaults(&self, change: impl FnOnce(&mut Defaults)) {
        change(&mut self.defaults.lock().unwrap());
    }
}

/// Collected while drawing and carried out afterwards.
#[derive(Debug)]
pub enum Action {
    Navigate(PathBuf),
    NewTab(PathBuf),
    /// A second window of FastFiles.
    NewWindow(PathBuf),
    SelectTab(usize),
    CloseTab(usize),
    Open(ItemId),
    Sort(SortBy),
    ToggleGroup(u32),
    Back,
    Forward,
    Up,
    Refresh,
    Do(Command),
    Rename(PathBuf, String),
    Pin(PathBuf),
    Unpin(PathBuf),
    /// Add this file to the favorites of FastFiles, or take it out.
    Favorite(PathBuf, bool),
    /// Open the folder that holds this file.
    Locate(PathBuf),
    /// Drag the selected files with the mouse.
    DragOut,
    SearchSubfolders,
    ClearSearch,
    /// Show the selected item large.
    Preview,
    SaveSettings,
    OpenWeb(String),
    SignIn(PathBuf),
}

/// How the app is started. Tests replace the parts that depend on this PC.
pub struct Options {
    pub paths: Vec<PathBuf>,
    pub settings_file: Option<PathBuf>,
    /// Read drives, pins and so on from Windows.
    pub live_places: bool,
    /// Window handle, which the login window belongs to.
    pub window: isize,
    /// Without folders in `paths`: open the window and the tabs of the last run.
    pub restore: bool,
    /// Where the window goes, if it was opened from another one.
    pub at: Option<Placement>,
    /// Never change the settings file, for the benchmark.
    pub read_only: bool,
}

pub struct FastFiles {
    pub(crate) env: Env,
    rx: Receiver<Msg>,
    pub(crate) tabs: Vec<Tab>,
    pub(crate) active: usize,
    next_tab: u64,
    pub(crate) sidebar: Sidebar,
    pub(crate) settings: Store,
    pub(crate) network: Network,
    media: Vec<Device>,
    window: isize,
    /// See `Options::at`.
    at: Option<Placement>,
    focused: bool,
    looked: Instant,
    /// Mouse and key events for the next frame.
    later: Vec<egui::Event>,
    /// Whether the tabs of this window are those to open next time.
    remember_tabs: bool,
    /// The tab, its kind of folder and its look in the last frame.
    seen: Option<(u64, tab::Place, Look)>,
    pub(crate) thumbs: Thumbs,
    /// The tab that is being dragged, and where in it the mouse holds it.
    pub(crate) drag_tab: Option<(u64, f32)>,
    /// Text of the address bar while it is being edited.
    pub(crate) address: Option<String>,
    pub(crate) focus_address: bool,
    pub(crate) undo: Vec<Undo>,
    /// File operations that are still running.
    pub(crate) jobs: usize,
    /// The selected item, large in front of everything.
    pub(crate) preview: Option<Preview>,
    /// The graphics driver frees large pictures only while more frames are drawn, so
    /// this many still follow after the preview was closed.
    frames_after: u8,
    /// Show this photo as soon as the tab with this number has loaded.
    open_photo: Option<(u64, PathBuf)>,
    /// Asking whether to delete for good.
    pub(crate) confirm: Option<Confirm>,
    /// There are files on the clipboard.
    pub(crate) can_paste: bool,
    sharing: Option<Sharing>,
    notice: Option<(String, Instant)>,
    /// Files that were cut, as path keys, while the clipboard has this number.
    pub(crate) cut: (HashSet<String>, u32),
    /// Path keys of the favorites in the settings.
    favorites: HashSet<String>,
    /// Turned off in tests, so they never start other programs.
    pub(crate) launch_files: bool,
    /// What Ctrl+N would have opened in a test.
    #[cfg(test)]
    pub(crate) new_windows: Vec<PathBuf>,
    /// What would be on the clipboard.
    #[cfg(test)]
    pub(crate) copied: Vec<PathBuf>,
}

/// The question before something is deleted without the Recycle Bin.
pub(crate) struct Confirm {
    files: Vec<PathBuf>,
    /// Why the Recycle Bin cannot be used. `None`: Shift+Delete.
    reason: Option<NoBin>,
}

/// Where new tabs start.
pub fn home() -> PathBuf {
    Page::Home.path()
}

impl FastFiles {
    pub fn new(ctx: &egui::Context, options: Options) -> Self {
        theme::apply(ctx);
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut settings = Store::open(options.settings_file);
        if options.read_only {
            settings.forget();
        }
        let defaults = Defaults {
            downloads: options.live_places.then(places::downloads).flatten().map(|p| winfs::path_key(&p)),
            looks: [settings.data.folders, settings.data.downloads, settings.data.gallery, settings.data.home],
            favorites: settings.data.favorites.clone(),
            show_hidden: settings.data.show_hidden,
            sequences: settings.data.sequences,
        };
        let favorites = settings.data.favorites.iter().map(|p| winfs::path_key(p)).collect();
        let env = Env { ctx: ctx.clone(), tx, defaults: Arc::new(Mutex::new(defaults)) };
        let mut sidebar = Sidebar::new(options.live_places);
        sidebar.load(&settings.data, &env);
        if options.live_places {
            let env = env.clone();
            let folders = env.clone();
            devices::watch(move || env.send(Msg::DrivesChanged));
            std::thread::spawn(move || folders.send(Msg::KnownFolders(places::known_folders())));
        }
        icons::set_yellow_folders(ctx, settings.data.yellow_folders);
        theme::set_black(ctx, settings.data.black);
        let mut thumbs = Thumbs::new(ctx);
        thumbs.app_icons = settings.data.app_icons;
        let mut app = Self {
            rx,
            tabs: Vec::new(),
            active: 0,
            next_tab: 0,
            sidebar,
            settings,
            network: Network::default(),
            media: Vec::new(),
            window: options.window,
            at: options.at,
            focused: true,
            looked: Instant::now(),
            later: Vec::new(),
            remember_tabs: options.restore && options.paths.is_empty(),
            seen: None,
            thumbs,
            drag_tab: None,
            address: None,
            focus_address: false,
            undo: Vec::new(),
            jobs: 0,
            preview: None,
            frames_after: 0,
            open_photo: None,
            confirm: None,
            can_paste: options.live_places && clipboard::has_files(),
            sharing: None,
            notice: None,
            cut: Default::default(),
            favorites,
            launch_files: true,
            #[cfg(test)]
            new_windows: Vec::new(),
            #[cfg(test)]
            copied: Vec::new(),
            env,
        };
        for path in options.paths {
            // Going by the name, because asking the disk could take long.
            let ext = path.extension().map(|ext| ext.to_string_lossy().to_lowercase()).unwrap_or_default();
            match path.parent().filter(|_| thumbs::is_photo(&ext)) {
                Some(folder) => {
                    app.open_photo = Some((app.next_tab, path.clone()));
                    app.add_tab(folder.to_path_buf());
                }
                None => app.add_tab(path),
            }
        }
        app.active = 0;
        if app.remember_tabs {
            app.restore();
        }
        if app.tabs.is_empty() {
            app.add_tab(home());
        }
        app.sidebar.rebuild(&app.settings.data);
        app.reveal();
        app
    }

    /// Puts the window back where it was in the last run. Its own title bar must be
    /// in place already, because that changes the size.
    pub fn place_window(&self) {
        let last = self.settings.data.window.filter(|_| self.remember_tabs);
        if let Some(place) = self.at.or_else(|| last.map(|last| window::uncovered(self.window, last))) {
            window::place(self.window, place);
            if place.maximized {
                self.env.ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
            }
        }
    }

    /// The tabs of the last run. Only the tab in front is loaded, and
    /// not even that if it would start Linux.
    fn restore(&mut self) {
        for path in self.settings.data.tabs.clone() {
            self.tabs.push(Tab::asleep(self.next_tab, path, &self.env));
            self.next_tab += 1;
        }
        self.active = self.settings.data.active_tab.min(self.tabs.len().saturating_sub(1));
        let env = self.env.clone();
        if let Some(tab) = self.tabs.get_mut(self.active).filter(|t| !winfs::is_wsl(&t.path)) {
            tab.refresh(&env);
        }
    }

    /// Notes what has changed since the last frame, for the next run.
    fn remember(&mut self) {
        let data = &mut self.settings.data;
        let tab = &self.tabs[self.active];
        let now = (tab.id, tab.place, tab.look());
        let mut changed = false;
        let before = self.seen.replace(now);
        if before.is_some_and(|b| (b.0, b.1) == (now.0, now.1) && b.2 != now.2) {
            let look = match tab.place {
                tab::Place::Folder => &mut data.folders,
                tab::Place::Downloads => &mut data.downloads,
                tab::Place::Gallery => &mut data.gallery,
                tab::Place::Home => &mut data.home,
            };
            *look = now.2;
            self.env.change_defaults(|d| d.looks[tab.place as usize] = now.2);
            changed = true;
        }
        if self.remember_tabs {
            if !self.tabs.iter().map(|t| &t.path).eq(&data.tabs) || data.active_tab != self.active {
                data.tabs = self.tabs.iter().map(|t| t.path.clone()).collect();
                data.active_tab = self.active;
                changed = true;
            }
            // Full screen is not a place to come back to.
            let full = self.preview.as_ref().is_some_and(|p| p.full_screen);
            let place = window::placement(self.window).filter(|_| !full);
            if place.is_some() && place != data.window {
                data.window = place;
                changed = true;
            }
        }
        if changed {
            self.settings.save_later();
        }
        if let Some(left) = self.settings.save_if_due() {
            self.env.ctx.request_repaint_after(left + Duration::from_millis(20));
        }
    }

    #[cfg(test)]
    pub fn set_downloads(&self, path: &Path) {
        self.env.change_defaults(|d| d.downloads = Some(winfs::path_key(path)));
    }

    /// For `window::attach`.
    pub fn shortcuts(&self) -> impl Fn(Shortcut) + Send + Sync + 'static {
        let env = self.env.clone();
        move |shortcut| env.send(Msg::Shortcut(shortcut))
    }

    /// Lets files be dragged into the window.
    pub fn accept_drops(&self) {
        let env = self.env.clone();
        drag::accept(self.window, &self.env.ctx, move |dropped| env.send(Msg::Dropped(dropped)));
    }

    pub(crate) fn tab(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }

    fn add_tab(&mut self, path: PathBuf) {
        self.tabs.push(Tab::new(self.next_tab, path, &self.env));
        self.next_tab += 1;
        self.active = self.tabs.len() - 1;
    }

    pub(crate) fn reveal(&mut self) {
        let path = &self.tabs[self.active].path;
        self.sidebar.follow(path, &self.settings.data, &self.env);
        match Page::of(path) {
            Some(Page::ThisPc) => {
                self.sidebar.ask(Source::ThisPc, &self.env);
                self.sidebar.ask(Source::Media, &self.env);
            }
            Some(Page::Network) if self.network.is_old() => {
                self.sidebar.ask(Source::Computers, &self.env);
            }
            _ => {}
        }
    }

    /// Shows what the search has found so far in the sidebar as well.
    fn list_computers(&mut self, done: bool) {
        let computers = self.network.computers();
        let settings = &self.settings.data;
        self.sidebar.set_places(Source::Computers, computers, done, settings, &self.env);
    }

    fn sign_in(&mut self, path: PathBuf) {
        let tab = self.tab();
        tab.login = Login::Waiting;
        tab.login_asked = true;
        if self.launch_files {
            let (env, window) = (self.env.clone(), self.window);
            std::thread::spawn(move || {
                let result = winfs::sign_in(window, &path);
                env.send(Msg::SignedIn { path, result });
            });
        }
    }

    fn signed_in(&mut self, path: &Path, result: Result<(), u32>) {
        const CANCELLED: u32 = 1223;
        let key = winfs::path_key(path);
        let env = self.env.clone();
        for tab in self.tabs.iter_mut().filter(|t| winfs::path_key(&t.path) == key) {
            match result {
                Ok(()) => tab.refresh(&env),
                Err(_) => tab.login = Login::Needed,
            }
        }
        match result {
            Ok(()) => self.sidebar.reload(path, &env),
            Err(CANCELLED) => {}
            Err(code) => {
                let error = io::Error::from_raw_os_error(code as i32);
                env.send(Msg::Notice(format!("Could not sign in: {}", tab::describe(&error))));
            }
        }
    }

    fn select_tab(&mut self, index: usize) {
        self.active = index;
        self.address = None;
        let env = self.env.clone();
        if self.tab().asleep {
            self.tab().refresh(&env);
        }
        self.reveal();
    }

    fn receive(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Folder { tab, load_gen, result } => {
                    if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab) {
                        tab.on_loaded(load_gen, result, &self.env);
                    }
                    let current = self.tab();
                    if current.login == Login::Needed && !current.login_asked {
                        let path = current.path.clone();
                        self.sign_in(path);
                    }
                }
                Msg::View { tab, view_gen, view } => {
                    if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab) {
                        tab.on_view(view_gen, view);
                    }
                }
                Msg::Space { tab, load_gen, space } => {
                    if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab) {
                        tab.on_space(load_gen, space);
                    }
                }
                Msg::Places { source, places, done } => {
                    self.sidebar.set_places(source, places, done, &self.settings.data, &self.env);
                }
                Msg::Probed { key, probe } => {
                    self.sidebar.set_probe(key, probe, &self.settings.data);
                }
                Msg::KnownFolders(known) => icons::set_known_folders(&self.env.ctx, known),
                Msg::DeviceSearch { done: false } => {
                    self.network.begin();
                    self.list_computers(false);
                }
                Msg::DeviceSearch { done: true } => {
                    self.network.finish();
                    for (device, gone) in self.network.devices(Group::Computers) {
                        if let Some(path) = device.path.as_ref().filter(|_| !device.known) {
                            let status = if gone { Status::Offline } else { Status::Online(None) };
                            let key = winfs::path_key(path);
                            self.sidebar.set_probe(key, status.into(), &self.settings.data);
                        }
                    }
                    self.list_computers(true);
                }
                Msg::Device(device) => {
                    if let Some(path) = device.path.as_ref().filter(|_| device.known) {
                        // A server in use may be off, which only asking it can tell.
                        self.sidebar.probe(&Place::new("", path, Kind::Network), &self.env);
                    }
                    self.network.add(device);
                    self.list_computers(false);
                }
                Msg::Media(media) => {
                    self.sidebar.answered(Source::Media);
                    self.media = media;
                }
                Msg::SignedIn { path, result } => self.signed_in(&path, result),
                Msg::Subfolders { path, result } => {
                    self.sidebar.set_children(&path, result, &self.settings.data);
                }
                Msg::DrivesChanged => self.sidebar.ask(Source::ThisPc, &self.env),
                Msg::Shortcut(shortcut) => self.shortcut(shortcut),
                Msg::Copied { count, cut, number } => {
                    let verb = if cut.is_some() { "Cut" } else { "Copied" };
                    self.cut = (cut.into_iter().flatten().collect(), number);
                    let text = if count == 1 { format!("{verb} 1 file") } else { format!("{verb} {} files", format_count(count)) };
                    self.notice = Some((text, Instant::now()));
                }
                Msg::Finished { result, rename } => self.finished(result, rename),
                Msg::Changed(dir) => self.changed(&[dir], &[], false),
                Msg::Settings(saved) => self.use_settings(&saved),
                Msg::Dropped(Dropped { files, to, copy, done }) => {
                    let job = if copy { Job::Copy { files, to } } else { Job::Move { files, to } };
                    self.run_then(job, false, move || drop(done));
                }
                Msg::StartRename => self.act(Action::Do(Command::Rename)),
                Msg::Share(files) => self.share(files),
                Msg::Notice(text) => self.notice = Some((text, Instant::now())),
                Msg::FollowLink { tab, from, to } => {
                    // Unless the user has moved on in the meantime.
                    if self.tab().id == tab && self.tab().path == from {
                        self.act(Action::Navigate(to));
                    }
                }
            }
        }
    }

    fn shortcut(&mut self, shortcut: Shortcut) {
        match shortcut {
            Shortcut::ClipboardChanged => {
                self.can_paste = clipboard::has_files();
                if clipboard::number() != self.cut.1 {
                    self.cut.0.clear();
                }
            }
            Shortcut::Paste => self.act(Action::Do(Command::Paste)),
            Shortcut::DeleteForever => self.act(Action::Do(Command::DeleteForever)),
            // Any message leads to a new frame.
            Shortcut::Redraw => {}
        }
    }

    pub(crate) fn ability(&self) -> Ability {
        let tab = &self.tabs[self.active];
        let page = Page::of(&tab.path);
        let files = Page::of_cards(&tab.path).is_none() && tab.error.is_none();
        // The shared folders of a computer can be opened, not changed.
        let server = winfs::server_of(&tab.path).is_some();
        let (any_folder, any_sequence) = tab.selected_kinds();
        Ability {
            place: files && page.is_none() && !server && tab.search.is_none(),
            files,
            fixed: server,
            selected: tab.selected_count(),
            any_folder,
            any_sequence,
            clipboard: self.can_paste,
            undo: !self.undo.is_empty(),
        }
    }

    /// Starts a file operation in the background.
    fn run(&mut self, job: Job, rename: bool) {
        self.run_then(job, rename, || ());
    }

    fn run_then(&mut self, job: Job, rename: bool, then: impl FnOnce() + Send + 'static) {
        self.jobs += 1;
        let env = self.env.clone();
        let running = fileops::Running::new();
        std::thread::spawn(move || {
            // Without an owner window: that would tie this window to the thread
            // of the operation, and a slow drive could freeze it.
            let result = fileops::run(job, 0);
            drop(running);
            then();
            env.send(Msg::Finished { result, rename });
        });
    }

    fn finished(&mut self, result: Result<Outcome, String>, rename: bool) {
        self.jobs = self.jobs.saturating_sub(1);
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(error) => {
                self.notice = Some((error, Instant::now()));
                return;
            }
        };
        if !outcome.ask_forever.is_empty() {
            let reason = outcome.ask_forever.iter().find_map(|f| fileops::no_bin(f)).unwrap_or(NoBin::Refused);
            self.confirm = Some(Confirm { files: outcome.ask_forever, reason: Some(reason) });
        }
        if !outcome.text.is_empty() {
            self.notice = Some((outcome.text, Instant::now()));
        }
        if let Some(undo) = outcome.undo {
            const STEPS: usize = 50;
            if self.undo.len() == STEPS {
                self.undo.remove(0);
            }
            self.undo.push(undo);
        }
        self.changed(&outcome.touched, &outcome.results, rename);
    }

    /// Loads these folders again wherever they are shown, and selects the new items.
    fn changed(&mut self, dirs: &[PathBuf], new: &[PathBuf], rename: bool) {
        let env = self.env.clone();
        for dir in dirs {
            let key = winfs::path_key(dir);
            // Results of a search below this folder may have changed as well.
            let inside = |t: &&mut Tab| t.search.is_some() && winfs::trail(dir).contains(&t.path);
            for tab in self.tabs.iter_mut().filter(inside) {
                tab.refresh(&env);
            }
            for tab in &mut self.tabs {
                if tab.asleep || tab.search.is_some() || winfs::path_key(&tab.path) != key {
                    continue;
                }
                let here = |path: &&PathBuf| winfs::parent(path).is_some_and(|p| winfs::path_key(&p) == key);
                let names: Vec<String> = new.iter().filter(here).map(|p| folder_label(p)).collect();
                if !names.is_empty() {
                    tab.select_later(names);
                    tab.rename_next = rename;
                }
                tab.refresh(&env);
            }
            self.sidebar.reload(dir, &env);
        }
        if !dirs.is_empty() {
            let gallery = |t: &&mut Tab| !t.asleep && matches!(Page::of(&t.path), Some(Page::Gallery | Page::Home));
            for tab in self.tabs.iter_mut().filter(gallery) {
                tab.refresh(&env);
            }
        }
    }

    fn share(&mut self, files: Shared) {
        if self.sharing.is_none() {
            match Sharing::new(self.window) {
                Ok(sharing) => self.sharing = Some(sharing),
                Err(error) => self.env.send(Msg::Notice(format!("Could not share: {error}"))),
            }
        }
        if let Some(Err(error)) = self.sharing.as_ref().map(|s| s.show(files)) {
            self.env.send(Msg::Notice(format!("Could not share: {error}")));
        }
    }

    /// Runs something that opens a window of Windows, and reports only problems.
    fn outside(&self, what: &'static str, job: impl FnOnce() -> Result<(), String> + Send + 'static) {
        if !self.launch_files {
            return;
        }
        let env = self.env.clone();
        std::thread::spawn(move || {
            if let Err(error) = job() {
                env.send(Msg::Notice(format!("{what}: {error}")));
            }
        });
    }

    fn command(&mut self, command: Command) {
        if !self.ability().allows(command) {
            return;
        }
        let dir = self.tab().path.clone();
        match command {
            Command::NewFolder => self.run(Job::New { dir, kind: NewKind::Folder }, true),
            Command::NewText => self.run(Job::New { dir, kind: NewKind::Text }, true),
            Command::Cut => self.copy(true),
            Command::Copy => self.copy(false),
            // The clipboard belongs to the whole PC, so tests leave it alone.
            Command::Paste if !self.launch_files => {}
            Command::Paste => self.run(Job::Paste { to: dir }, false),
            Command::Rename => self.tab().start_rename(),
            Command::Delete => {
                let files = self.selected_files();
                self.run(Job::Delete { files, forever: false }, false);
            }
            Command::DeleteForever => {
                self.confirm = Some(Confirm { files: self.selected_files(), reason: None });
            }
            Command::CopyPath => self.copy_path(),
            Command::Undo => {
                if let Some(undo) = self.undo.pop() {
                    self.run(Job::Undo(undo), false);
                }
            }
            Command::SelectAll => self.tab().select_all(),
            Command::OpenWith => {
                if let Some(file) = self.first_selected() {
                    self.outside("Open with", move || shell::open_with(0, &file));
                }
            }
            Command::Terminal => {
                let (folder, _) = self.tab().selected_kinds();
                let one = self.tab().selected_count() == 1;
                let target = self.first_selected().filter(|_| folder && one).unwrap_or(dir);
                self.outside("Terminal", move || shell::terminal(&target));
            }
            Command::Properties => {
                let mut files = self.selected_files();
                if files.is_empty() {
                    files.push(dir);
                }
                self.outside("Properties", move || shell::properties(&files));
            }
            Command::Share => {
                let (files, env) = (self.selected_files(), self.env.clone());
                self.outside("Share", move || {
                    env.send(Msg::Share(shell::prepare_share(&files)?));
                    Ok(())
                });
            }
            Command::MoreOptions => {
                let (files, env, at) = (self.selected_files(), self.env.clone(), window::cursor());
                self.notice = Some(("Loading the Windows menu…".into(), Instant::now()));
                self.outside("Windows menu", move || {
                    let tell = |progress| match progress {
                        Progress::Loaded => env.send(Msg::Notice(String::new())),
                        Progress::Started => env.send(Msg::Changed(dir.clone())),
                    };
                    match shell::windows_menu(&files, &dir, at, &tell)? {
                        Chosen::Nothing => {}
                        Chosen::Rename => env.send(Msg::StartRename),
                        Chosen::Command => env.send(Msg::Changed(dir.clone())),
                    }
                    Ok(())
                });
            }
        }
    }

    fn first_selected(&mut self) -> Option<PathBuf> {
        let tab = self.tab();
        tab.selected().first().map(|&id| tab.folder.open_path(id))
    }

    /// The real files behind the selection.
    fn selected_files(&mut self) -> Vec<PathBuf> {
        let tab = self.tab();
        tab.selected().into_iter().flat_map(|id| tab.folder.files(id)).collect()
    }

    fn copy(&mut self, cut: bool) {
        let paths = self.selected_files();
        let tab = self.tab();
        // Copying must not download a file that is only in the cloud.
        let cloud_only = tab.selected().iter().any(|&id| tab.folder.entry(id).is_cloud_only());
        self.copy_files(paths, cut, cloud_only);
    }

    fn copy_files(&mut self, paths: Vec<PathBuf>, cut: bool, cloud_only: bool) {
        #[cfg(test)]
        self.copied.clone_from(&paths);
        if paths.is_empty() || !self.launch_files {
            return;
        }
        let env = self.env.clone();
        std::thread::spawn(move || {
            let result = clipboard::put_files(&paths, cut, cloud_only);
            env.send(match result {
                Ok(number) => {
                    let keys = cut.then(|| paths.iter().map(|p| winfs::path_key(p)).collect());
                    Msg::Copied { count: paths.len(), cut: keys, number }
                }
                Err(error) => Msg::Notice(format!("Could not copy: {error}")),
            });
        });
    }

    /// The only command that copies text.
    fn copy_path(&mut self) {
        let tab = self.tab();
        let mut paths: Vec<String> =
            tab.selected().iter().map(|&id| tab.folder.open_path(id).to_string_lossy().into_owned()).collect();
        if paths.is_empty() {
            paths.push(tab.path.to_string_lossy().into_owned());
        }
        self.env.ctx.copy_text(paths.join("\r\n"));
    }

    pub(crate) fn act(&mut self, action: Action) {
        let before = (self.active, self.tab().path.clone());
        let env = self.env.clone();
        match action {
            Action::Navigate(path) => self.tab().navigate(path, &env),
            Action::NewTab(path) => self.add_tab(path),
            Action::NewWindow(path) => self.new_window(&path),
            Action::SelectTab(index) => self.select_tab(index),
            Action::CloseTab(index) => {
                if self.tabs.len() > 1 {
                    self.tabs.remove(index);
                    if index < self.active || self.active == self.tabs.len() {
                        self.active -= 1;
                    }
                    self.select_tab(self.active);
                }
            }
            Action::Open(id) => self.open(id),
            Action::Sort(sort) => {
                let params = &mut self.tab().params;
                params.descending = params.sort == sort && !params.descending;
                params.sort = sort;
                self.tab().update_view(&env);
            }
            Action::ToggleGroup(key) => self.tab().toggle_group(key, &env),
            Action::Back => self.tab().back(&env),
            Action::Forward => self.tab().forward(&env),
            Action::Up => self.tab().up(&env),
            Action::Refresh => {
                self.tab().refresh(&env);
                let path = self.tab().path.clone();
                self.sidebar.reload(&path, &env);
                self.sidebar.refresh(&self.settings.data, &env);
                match Page::of(&path) {
                    Some(Page::Network) => self.sidebar.ask(Source::Computers, &env),
                    Some(Page::ThisPc) => self.sidebar.ask(Source::Media, &env),
                    Some(Page::Gallery | Page::Home) | None => {}
                }
            }
            Action::Do(command) => self.command(command),
            Action::Rename(file, name) => self.run(Job::Rename { file, name }, false),
            Action::Pin(path) => {
                self.sidebar.pin(&path, &mut self.settings.data, &env);
                self.settings.save();
            }
            Action::Unpin(path) => {
                self.sidebar.unpin(&path, &mut self.settings.data);
                self.settings.save();
            }
            Action::Favorite(path, add) => {
                let (key, data) = (winfs::path_key(&path), &mut self.settings.data);
                data.favorites.retain(|p| winfs::path_key(p) != key);
                if add {
                    data.favorites.push(path);
                }
                self.favorites = data.favorites.iter().map(|p| winfs::path_key(p)).collect();
                env.change_defaults(|d| d.favorites = data.favorites.clone());
                self.settings.save();
                for tab in self.tabs.iter_mut().filter(|t| !t.asleep && Page::of(&t.path) == Some(Page::Home)) {
                    tab.refresh(&env);
                }
            }
            Action::DragOut => {
                let files = self.selected_files();
                let Some(dir) = files.first().and_then(|f| winfs::parent(f)) else { return };
                drag::start(&env.ctx.clone(), files, self.window, move || env.send(Msg::Changed(dir.clone())));
            }
            Action::Locate(file) => self.tab().locate(&file, &env),
            Action::SearchSubfolders => self.tab().search_subfolders(&env),
            Action::ClearSearch => {
                self.tab().params.filter.clear();
                self.tab().update_view(&env);
            }
            Action::Preview => self.open_preview(),
            Action::SaveSettings => self.settings.save(),
            Action::SignIn(path) => self.sign_in(path),
            Action::OpenWeb(address) => {
                // Checked again here, since devices choose this text.
                if let Some(address) = winfs::web_address(&address).filter(|_| self.launch_files) {
                    std::thread::spawn(move || {
                        if let Err(error) = winfs::open_file(Path::new(&address)) {
                            env.send(Msg::Notice(format!("{address}: {error}")));
                        }
                    });
                }
            }
        }
        if before != (self.active, self.tab().path.clone()) {
            self.address = None;
            self.reveal();
        }
    }

    /// Each window is a program of its own, so that one can never slow down the other.
    fn new_window(&mut self, path: &Path) {
        #[cfg(test)]
        self.new_windows.push(path.to_path_buf());
        // It starts with the newest settings.
        self.settings.save();
        let at = window::beside(self.window).and_then(|at| serde_json::to_string(&at).ok());
        let settings = self.settings.file().map(Path::to_path_buf);
        let path = path.to_path_buf();
        self.outside("New window", move || {
            let program = std::env::current_exe().map_err(|e| e.to_string())?;
            let mut command = std::process::Command::new(program);
            if let Some(settings) = settings {
                command.arg("--settings").arg(settings);
            }
            if let Some(at) = at {
                command.arg("--window").arg(at);
            }
            command.arg(path).spawn().map(drop).map_err(|e| e.to_string())
        });
    }

    /// Another window may have changed the pins, the colors and so on.
    fn use_settings(&mut self, saved: &Saved) {
        if !self.settings.adopt(saved) {
            return;
        }
        let data = &self.settings.data;
        self.favorites = data.favorites.iter().map(|p| winfs::path_key(p)).collect();
        self.env.change_defaults(|d| {
            d.looks = [data.folders, data.downloads, data.gallery, data.home];
            d.favorites = data.favorites.clone();
            d.show_hidden = data.show_hidden;
            d.sequences = data.sequences;
        });
        icons::set_yellow_folders(&self.env.ctx, data.yellow_folders);
        theme::set_black(&self.env.ctx, data.black);
        self.thumbs.app_icons = data.app_icons;
        self.sidebar.rebuild(data);
    }

    /// The photo that FastFiles was started with.
    fn show_photo(&mut self) {
        let Some((tab, _)) = &self.open_photo else { return };
        let Some(index) = self.tabs.iter().position(|t| t.id == *tab) else {
            self.open_photo = None;
            return;
        };
        let tab = &mut self.tabs[index];
        if tab.loading || tab.view_pending() {
            return;
        }
        let Some((_, photo)) = self.open_photo.take() else { return };
        let wanted = photo.file_name().map(|name| name.to_string_lossy().to_lowercase()).unwrap_or_default();
        let has = |id: &ItemId| tab.folder.frames(*id).iter().any(|entry| entry.name.to_lowercase() == wanted);
        if let Some(id) = tab.order.iter().copied().find(has) {
            tab.select_only(id);
            tab.scroll_to_cursor = true;
            self.active = index;
            self.open_preview();
            if let Some(preview) = &mut self.preview {
                preview.start = Some(photo);
            }
        }
    }

    /// Whether the viewer opens this item, and not another program.
    fn is_for_viewer(&self, id: ItemId) -> bool {
        let folder = &self.tabs[self.active].folder;
        let entry = folder.entry(id);
        self.settings.data.open_photos
            && !entry.is_dir()
            && (thumbs::is_photo(entry.ext()) || folder.sequence(id).is_some())
            // Opening one that is only online is meant to download it.
            && !folder.frames(id).iter().any(|frame| frame.is_cloud_only())
    }

    fn open(&mut self, id: ItemId) {
        if self.is_for_viewer(id) {
            self.tab().select_only(id);
            self.open_preview();
            if self.preview.is_some() {
                return;
            }
        }
        let folder = &self.tab().folder;
        let path = folder.open_path(id);
        if folder.entry(id).is_dir() {
            return self.act(Action::Navigate(path));
        }
        self.open_file(path);
    }

    fn open_file(&mut self, path: PathBuf) {
        let (env, launch) = (self.env.clone(), self.launch_files);
        let (tab, from) = (self.tab().id, self.tab().path.clone());
        std::thread::spawn(move || {
            if let Some(to) = places::linked_folder(&path) {
                env.send(Msg::FollowLink { tab, from, to });
            } else if launch && let Err(error) = winfs::open_file(&path) {
                env.send(Msg::Notice(format!("{}: {error}", folder_label(&path))));
            }
        });
    }

    /// Changes the input of the next frame. egui looks for what was pressed under the
    /// last position of the mouse in a frame. If the mouse already moved on in the same
    /// frame, that is another file, so the rest has to wait for the next frame.
    pub fn before_frame(&mut self, ctx: &egui::Context, input: &mut egui::RawInput) {
        let mut events = std::mem::take(&mut self.later);
        events.append(&mut input.events);
        let is_button = |e: &egui::Event| matches!(e, egui::Event::PointerButton { .. });
        let is_move = |e: &egui::Event| matches!(e, egui::Event::PointerMoved(_));
        if let Some(button) = events.iter().position(is_button)
            && let Some(moved) = events[button..].iter().position(is_move)
        {
            self.later = events.split_off(button + moved);
            ctx.request_repaint();
        }
        input.events = events;
    }

    /// Draws one frame.
    pub fn draw(&mut self, ui: &mut Ui) {
        self.receive();
        self.thumbs.begin_frame(ui.ctx());
        let mut actions = Vec::new();
        if self.frames_after > 0 {
            self.frames_after -= 1;
            ui.ctx().request_repaint();
        }
        self.show_photo();
        self.keyboard(ui.ctx(), &mut actions);
        self.look_again(ui.ctx());
        drag::begin_frame(ui.ctx(), self.confirm.is_none() && self.preview.is_none());
        if self.preview.is_some() && self.draw_preview(ui, &mut actions) {
            self.finish_frame(ui, actions);
            return;
        }

        let can = self.ability();
        let bar = |color| Frame::new().fill(color);
        Panel::top("title bar")
            .frame(bar(theme::colors().title))
            .exact_size(toolbar::TITLE_BAR)
            .show_separator_line(false)
            .show(ui, |ui| self.title_bar(ui, &mut actions));
        Panel::top("address row")
            .frame(bar(theme::colors().panel))
            .exact_size(52.0)
            .show_separator_line(false)
            .show(ui, |ui| self.address_row(ui, &mut actions));
        Panel::top("command row")
            .frame(bar(theme::colors().panel))
            .exact_size(44.0)
            .show(ui, |ui| self.command_row(ui, can, &mut actions));
        Panel::bottom("status")
            .frame(bar(theme::colors().side).inner_margin(Margin::symmetric(14, 5)))
            .show(ui, |ui| self.status(ui));
        let side = bar(theme::colors().side);
        if self.settings.data.sidebar {
            let width = self.settings.data.sidebar_width.clamp(140.0, 600.0);
            let panel = Panel::left("sidebar").frame(side).default_size(width).size_range(140.0..=600.0);
            let shown = panel.show(ui, |ui| {
                let path = &self.tabs[self.active].path;
                self.sidebar.show(ui, path, &mut self.settings.data, &self.env, &mut actions);
            });
            // Remember the width once the drag is over.
            let now = shown.response.rect.width();
            if (now - width).abs() > 1.0 && !ui.input(|i| i.pointer.any_down()) {
                self.settings.data.sidebar_width = now;
                self.settings.save();
            }
        }
        let page = Page::of_cards(&self.tabs[self.active].path);
        let device = page.and_then(|page| self.selected_device(page));
        let details = Panel::right("details")
            .frame(side.inner_margin(Margin::symmetric(12, 4)))
            .default_size(250.0)
            .min_size(160.0);
        if let Some((device, offline)) = device {
            details.show(ui, |ui| pages::device_details(ui, device, offline, &mut actions));
        } else if self.settings.data.details && page.is_none() {
            details.show(ui, |ui| {
                views::details(ui, &self.tabs[self.active], &mut self.thumbs);
            });
        }
        egui::CentralPanel::default().frame(Frame::new().fill(theme::colors().background)).show(ui, |ui| {
            self.contents(ui, can, &mut actions);
        });
        self.finish_frame(ui, actions);
    }

    fn finish_frame(&mut self, ui: &Ui, actions: Vec<Action>) {
        self.ask_forever(ui.ctx());
        self.thumbs.end_frame();
        for action in actions {
            self.act(action);
        }
        self.remember();
    }

    fn open_preview(&mut self) {
        let tab = self.tab();
        if tab.cursor_row().is_none_or(|row| !tab.is_selected(tab.order[row])) {
            match tab.selected().first() {
                Some(&id) => tab.cursor = Some(id),
                None => tab.move_by(0, false),
            }
        }
        if tab.cursor_row().is_some() && Page::of_cards(&tab.path).is_none() && tab.error.is_none() {
            self.preview = Some(Preview::new());
        }
    }

    fn close_preview(&mut self) {
        self.frames_after = 200;
        if self.preview.take().is_some_and(|p| p.full_screen) {
            self.env.ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        self.env.ctx.request_repaint();
    }

    fn full_screen(&mut self) {
        if let Some(preview) = &mut self.preview {
            preview.full_screen = !preview.full_screen;
            self.env.ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(preview.full_screen));
        }
    }

    /// Returns false if there is nothing to show any more.
    fn draw_preview(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) -> bool {
        let tab = &self.tabs[self.active];
        let Some((row, id)) = tab.cursor_row().map(|row| (row, tab.order[row])) else {
            // While a folder loads again, its files are gone for a moment.
            if !tab.loading && !tab.view_pending() {
                self.close_preview();
            }
            return self.preview.is_some();
        };
        let Some(preview) = &mut self.preview else { return false };
        let full = preview.full_screen;
        // As large as the screen, so that full screen is sharp as well.
        let ctx = ui.ctx().clone();
        let monitor = ctx.input(|i| i.viewport().monitor_size).map_or(0.0, |size| size.max_elem());
        let side = (monitor.max(ui.max_rect().size().max_elem()) * ctx.pixels_per_point()) as u32;
        let place = (row + 1, tab.order.len());
        preview.show_item(&ctx, &tab.folder, id, side.clamp(1280, 4096));
        if full {
            window::set_title_bar(window::TitleBar::default());
        } else {
            Panel::top("title bar")
                .frame(Frame::new().fill(theme::colors().title))
                .exact_size(toolbar::TITLE_BAR)
                .show_separator_line(false)
                .show(ui, |ui| self.title_bar(ui, actions));
        }
        let mut fps = self.settings.data.fps;
        let frame = Frame::new().fill(egui::Color32::BLACK);
        let shown = egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            let (tab, preview) = (&self.tabs[self.active], self.preview.as_mut()?);
            Some(preview.show(ui, &tab.folder, id, place, &mut self.thumbs, &mut fps))
        });
        self.show_notice(&ctx);
        if fps != self.settings.data.fps {
            self.settings.data.fps = fps;
            self.settings.save_later();
        }
        match shown.inner {
            Some(Wish::Close) => self.close_preview(),
            Some(Wish::FullScreen) => self.full_screen(),
            Some(Wish::Go(by)) => self.go(by),
            Some(Wish::Open) => self.open_elsewhere(actions),
            Some(Wish::Do(command)) => self.do_with_shown(command),
            _ => {}
        }
        true
    }

    /// The status bar is not visible in the preview.
    fn show_notice(&mut self, ctx: &egui::Context) {
        const SHOWN: Duration = Duration::from_secs(3);
        let Some((text, since)) = self.notice.as_ref().filter(|(text, _)| !text.is_empty()) else { return };
        let Some(left) = SHOWN.checked_sub(since.elapsed()) else { return };
        let area = egui::Area::new(Id::unique("preview notice")).order(egui::Order::Foreground);
        area.interactable(false).anchor(egui::Align2::CENTER_BOTTOM, vec2(0.0, -100.0)).show(ctx, |ui| {
            let frame = Frame::new().fill(theme::PURPLE).corner_radius(8.0).inner_margin(Margin::symmetric(16, 9));
            frame.show(ui, |ui| ui.label(RichText::new(text).size(15.0).color(egui::Color32::WHITE)));
        });
        ctx.request_repaint_after(left);
    }

    /// The keys while the preview is open.
    fn preview_keys(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        // The right-click menu has the keys, such as Esc.
        if egui::Popup::is_any_open(ctx) {
            return;
        }
        for (modifiers, key, command) in [
            (Modifiers::CTRL | Modifiers::SHIFT, Key::C, Command::CopyPath),
            (Modifiers::ALT, Key::Enter, Command::Properties),
        ] {
            if ctx.input_mut(|i| i.consume_key(modifiers, key)) {
                return self.do_with_shown(command);
            }
        }
        // In a text, Ctrl+C copies the words that are selected.
        let text = self.preview.as_ref().is_some_and(Preview::is_text);
        if !text && ctx.input(|i| i.events.contains(&Event::Copy)) {
            self.do_with_shown(Command::Copy);
        }
        let pressed = |key: Key| ctx.input_mut(|i| i.consume_key(Modifiers::NONE, key));
        if pressed(Key::Space) || pressed(Key::Escape) {
            return self.close_preview();
        }
        if pressed(Key::F11) || pressed(Key::F) {
            self.full_screen();
        }
        for (key, by) in [(Key::ArrowLeft, -1), (Key::ArrowRight, 1)] {
            if pressed(key) {
                self.go(by);
            }
        }
        // As text, because < and > are on other keys on each keyboard.
        let signs: Vec<String> = ctx.input(|i| {
            let signs = i.events.iter().filter_map(|e| match e {
                egui::Event::Text(text) => Some(text.clone()),
                _ => None,
            });
            signs.collect()
        });
        for text in &signs {
            match text.as_str() {
                "<" | "," => self.go(-1),
                ">" | "." => self.go(1),
                _ => {}
            }
        }
        for (key, by) in
            [(Key::ArrowUp, -1), (Key::ArrowDown, 1), (Key::Home, isize::MIN + 1), (Key::End, isize::MAX)]
        {
            if pressed(key) {
                self.go_to_file(by, false);
            }
        }
        if let Some(preview) = &mut self.preview
            && pressed(Key::P)
        {
            preview.toggle_play();
        }
        if let Some(preview) = &mut self.preview {
            for text in signs {
                match text.as_str() {
                    "+" | "=" => preview.zoom_by(1.25),
                    "-" => preview.zoom_by(0.8),
                    "0" => preview.fit(),
                    "1" => preview.real_size(),
                    "r" | "R" => preview.rotate(),
                    _ => {}
                }
            }
        }
        if pressed(Key::Enter) {
            self.open_elsewhere(actions);
        }
    }

    /// For the one file on the screen, even if it is part of a sequence.
    fn do_with_shown(&mut self, command: Command) {
        let Some((file, online)) = self.preview.as_ref().and_then(Preview::file) else { return };
        let file = file.to_path_buf();
        match command {
            Command::Copy => self.copy_files(vec![file], false, online),
            Command::CopyPath => {
                self.env.ctx.copy_text(file.to_string_lossy().into_owned());
                self.notice = Some(("Copied the path".into(), Instant::now()));
            }
            Command::OpenWith => self.outside("Open with", move || shell::open_with(0, &file)),
            Command::Properties => self.outside("Properties", move || shell::properties(&[file])),
            _ => {}
        }
    }

    /// Opens what the viewer shows in its default program.
    fn open_elsewhere(&mut self, actions: &mut Vec<Action>) {
        let Some(id) = self.tab().cursor else { return };
        let photo = self.preview.as_ref().and_then(|p| p.photo()).map(Path::to_path_buf);
        self.close_preview();
        let folder = &self.tab().folder;
        match photo {
            _ if folder.entry(id).is_dir() => actions.push(Action::Open(id)),
            Some(photo) => self.open_file(photo),
            None => {
                let file = folder.open_path(id);
                self.open_file(file);
            }
        }
    }

    /// To the next picture: of the same sequence, or else the next file.
    fn go(&mut self, by: isize) {
        if !self.preview.as_mut().is_some_and(|preview| preview.step(by)) {
            self.go_to_file(by, by < 0);
        }
    }

    fn go_to_file(&mut self, by: isize, backwards: bool) {
        if let Some(preview) = &mut self.preview {
            preview.backwards = backwards;
        }
        self.tab().move_by(by, false);
    }

    fn selected_device(&self, page: Page) -> Option<(&Device, bool)> {
        let id = self.tabs[self.active].device.as_ref()?;
        match page {
            Page::Network => self.network.get(id),
            Page::ThisPc => {
                let device = self.media.iter().find(|d| d.id == *id)?;
                Some((self.network.like(device).unwrap_or(device), false))
            }
            Page::Gallery | Page::Home => None,
        }
    }

    /// Pins and network locations can change in File Explorer, so check them
    /// when the window gets the focus back.
    fn look_again(&mut self, ctx: &egui::Context) {
        let focused = ctx.input(|i| i.focused);
        let returned = focused && !std::mem::replace(&mut self.focused, focused);
        if returned && self.looked.elapsed() > Duration::from_secs(5) {
            self.looked = Instant::now();
            self.sidebar.ask(Source::WindowsPins, &self.env);
            self.sidebar.ask(Source::ThisPc, &self.env);
        }
        let env = self.env.clone();
        if returned {
            let env = env.clone();
            self.settings.look(move |saved| env.send(Msg::Settings(Box::new(saved))));
        }
        let tab = self.tab();
        // Other programs may have changed the files in the meantime.
        let page = Page::of(&tab.path);
        let can_change = page.is_none() || page == Some(Page::Home);
        if returned && !tab.loading && !tab.asleep && tab.error.is_none() && can_change && tab.search.is_none() {
            tab.refresh(&env);
        }
    }

    /// The question before anything is deleted for good.
    fn ask_forever(&mut self, ctx: &egui::Context) {
        let Some(confirm) = &self.confirm else { return };
        let frame = Frame::window(&ctx.global_style()).inner_margin(Margin::same(20));
        let modal = egui::Modal::new(Id::unique("ask forever")).frame(frame).show(ctx, |ui| {
            ui.set_width(400.0);
            ui.label(RichText::new("Delete permanently?").size(18.0).family(theme::bold()));
            ui.add_space(8.0);
            let what = match &confirm.files[..] {
                [file] => format!("“{}”", folder_label(file)),
                files => format!("{} items", format_count(files.len())),
            };
            ui.add(egui::Label::new(RichText::new(what).size(14.5)).wrap());
            ui.add_space(6.0);
            if let Some(reason) = confirm.reason {
                ui.label(reason.explain());
            }
            ui.colored_label(theme::WARN, "This is permanent. You can't undo it.");
            ui.add_space(16.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().button_padding = vec2(16.0, 8.0);
                let delete = RichText::new("Delete permanently").color(egui::Color32::WHITE);
                let delete = ui.add(egui::Button::new(delete).fill(theme::CLOSE).corner_radius(6.0));
                let cancel = ui.add(egui::Button::new("Cancel").fill(theme::colors().raised).corner_radius(6.0));
                if ui.memory(|m| m.focused().is_none()) {
                    // So that Enter does not delete.
                    cancel.request_focus();
                }
                (delete.clicked(), cancel.clicked())
            })
            .inner
        });
        let (delete, cancel) = modal.inner;
        if delete && let Some(confirm) = self.confirm.take() {
            self.run(Job::Delete { files: confirm.files, forever: true }, false);
        } else if cancel || modal.should_close() {
            self.confirm = None;
        }
    }

    fn contents(&mut self, ui: &mut Ui, can: Ability, actions: &mut Vec<Action>) {
        let tab = &mut self.tabs[self.active];
        let message = |ui: &mut Ui, text: &str| {
            ui.add_space(48.0);
            ui.vertical_centered(|ui| ui.label(RichText::new(text).size(15.0).weak()));
        };
        if let Some(page) = Page::of_cards(&tab.path) {
            let (selected, filter) = (&mut tab.device, &tab.params.filter);
            return match page {
                Page::ThisPc => {
                    pages::this_pc(ui, &self.sidebar, &self.media, selected, filter, actions);
                }
                Page::Network => {
                    pages::network(ui, &self.network, &self.sidebar, selected, filter, actions);
                }
                Page::Gallery | Page::Home => {}
            };
        }
        if let Some(error) = &tab.error {
            match tab.login {
                Login::No => message(ui, error),
                Login::Offer => {
                    message(ui, error);
                    ui.add_space(8.0);
                    ui.vertical_centered(|ui| {
                        if ui.button("Sign in with another account").clicked() {
                            actions.push(Action::SignIn(tab.path.clone()));
                        }
                    });
                }
                login => pages::sign_in(ui, &tab.path, login == Login::Waiting, actions),
            }
            return;
        }
        if tab.asleep {
            // Restored from the last run. Linux only starts when it is asked for.
            message(ui, "Linux is not started yet");
            ui.add_space(8.0);
            ui.vertical_centered(|ui| {
                if ui.button("Open").clicked() {
                    actions.push(Action::Refresh);
                }
            });
            return;
        }
        search_bar(ui, tab, actions);
        let mut around = Around {
            pinned: &self.sidebar.pinned,
            cut: &self.cut.0,
            favorites: &self.favorites,
            can,
            top: None,
        };
        let nothing = tab.order.is_empty() && tab.groups.is_empty();
        let quick;
        if tab.place == tab::Place::Home {
            let places = self.sidebar.quick_cards(&self.settings.data);
            quick = QuickAccess {
                places: QuickAccess::filter(places, &tab.params.filter),
                pinned: &self.sidebar.pinned,
                message: match (nothing && !tab.loading, tab.params.is_filtered()) {
                    (false, _) => "",
                    (true, true) => "No files match the search or filter",
                    (true, false) => "Files you open show up here",
                },
            };
            around.top = Some(&quick);
        }
        if nothing && around.top.is_none() {
            views::background(ui, tab, around, actions);
            if tab.loading {
                // Most folders load faster than this, so nothing flickers.
                let wait = Duration::from_millis(150);
                let waited = tab.started.elapsed();
                if waited > wait {
                    let text = if tab.search.is_some() { "Nothing found yet" } else { sidebar::waiting_text(&tab.path, waited) };
                    message(ui, text);
                    if text == "Offline" {
                        ui.vertical_centered(|ui| ui.weak("No answer. This appears as soon as it responds, or press F5."));
                    }
                    ui.ctx().request_repaint_after(Duration::from_millis(500));
                } else {
                    ui.ctx().request_repaint_after(wait);
                }
            } else if tab.params.is_filtered() {
                message(ui, "Nothing matches the search or filter");
            } else if Page::of(&tab.path) == Some(Page::Gallery) {
                message(ui, "No photos or videos in your Pictures and Videos folders");
            } else {
                message(ui, "This folder is empty");
            }
            return;
        }
        if tab.grid {
            views::grid(ui, tab, &mut self.thumbs, self.settings.data.tile, around, actions);
        } else {
            views::list(ui, tab, &mut self.thumbs, around, actions);
        }
    }

    pub(crate) fn edit_address(&mut self) {
        let path = &self.tab().path;
        let page = Page::of(path).map(|page| page.title().to_owned());
        self.address = Some(page.unwrap_or_else(|| path.to_string_lossy().into_owned()));
        self.focus_address = true;
        self.env.ctx.request_repaint();
    }

    fn status(&mut self, ui: &mut Ui) {
        let tab = &self.tabs[self.active];
        let weak = |ui: &mut Ui, text: String| ui.label(RichText::new(text).color(theme::WEAK));
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 16.0;
            if let Some(target) = drag::target(ui.ctx()) {
                let verb = if target.copy { "Copy" } else { "Move" };
                ui.label(format!("{verb} to {}", folder_label(&target.to)));
                return;
            }
            let shown = tab.count();
            let page = Page::of_cards(&tab.path);
            let items = |n: usize| if n == 1 { "1 item".into() } else { format!("{} items", format_count(n)) };
            let text = match page {
                Some(Page::ThisPc) => {
                    format!("{} drives and locations", self.sidebar.drives().len() + self.media.len())
                }
                Some(Page::Network) if self.network.count() == 1 => "1 device".into(),
                Some(_) => format!("{} devices", format_count(self.network.count())),
                None if tab.params.is_filtered() => {
                    format!("{} of {}", format_count(shown), items(tab.folder.entries.len()))
                }
                None => items(shown),
            };
            let label = weak(ui, text);
            if let Some(stats) = tab.stats.filter(|_| page.is_none()) {
                let ms = stats.total().as_secs_f64() * 1000.0;
                let files = format_count(tab.folder.entries.len());
                label.on_hover_text(format!("{files} files and folders, loaded in {ms:.1} ms"));
            }
            if page.is_none() {
                if tab.selected_count() > 0 {
                    let (count, size) = (format_count(tab.selected_count()), views::format_size(tab.selected_size()));
                    let (folders, _) = tab.selected_kinds();
                    // The size of a folder is not known without looking through it.
                    let only_folders = folders && tab.selected_size() == 0;
                    weak(ui, if only_folders { format!("{count} selected") } else { format!("{count} selected, {size}") });
                }
                let sequences = tab.folder.sequences.len();
                if sequences > 0 && tab.params.group_sequences {
                    weak(ui, if sequences == 1 { "1 sequence".into() } else { format!("{} sequences", format_count(sequences)) });
                }
                if tab.folder.hidden > 0 && !tab.params.show_hidden {
                    weak(ui, format!("{} hidden", format_count(tab.folder.hidden)));
                }
            }
            if self.jobs > 0 {
                ui.colored_label(theme::LIGHT, "Working…");
            }
            if let Some((notice, since)) = &self.notice {
                if since.elapsed() < Duration::from_secs(8) && !notice.is_empty() {
                    ui.colored_label(theme::WARN, notice);
                    ui.ctx().request_repaint_after(Duration::from_secs(1));
                } else {
                    self.notice = None;
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if tab.loading && tab.started.elapsed() > Duration::from_millis(150) {
                    weak(ui, "Loading…".into());
                } else if let Some(space) = tab.space {
                    weak(ui, space.text());
                }
            });
        });
    }

    fn keyboard(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let typing = ctx.text_edit_focused();
        // While a question is open, nothing else reacts to keys.
        let asking = self.confirm.is_some();
        window::set_typing(typing || asking || self.preview.is_some());
        if asking {
            return;
        }
        if self.preview.is_some() {
            return self.preview_keys(ctx, actions);
        }
        let menu_open = egui::Popup::is_any_open(ctx);
        let pressed = |modifiers: Modifiers, key: Key| {
            ctx.input_mut(|i| i.consume_key(modifiers, key))
        };

        if pressed(Modifiers::CTRL, Key::T) {
            actions.push(Action::NewTab(home()));
        }
        // Ctrl+Shift+N makes a folder.
        if !ctx.input(|i| i.modifiers.shift) && pressed(Modifiers::CTRL, Key::N) {
            actions.push(Action::NewWindow(self.tab().path.clone()));
        }
        if pressed(Modifiers::CTRL, Key::W) {
            actions.push(Action::CloseTab(self.active));
        }
        let count = self.tabs.len();
        if pressed(Modifiers::CTRL | Modifiers::SHIFT, Key::Tab) {
            self.select_tab((self.active + count - 1) % count);
        } else if pressed(Modifiers::CTRL, Key::Tab) {
            self.select_tab((self.active + 1) % count);
        }
        if pressed(Modifiers::CTRL, Key::L) || pressed(Modifiers::ALT, Key::D) || pressed(Modifiers::NONE, Key::F4) {
            self.edit_address();
        }
        if pressed(Modifiers::CTRL, Key::F) {
            self.focus_filter(ctx);
        }
        if pressed(Modifiers::NONE, Key::F5) {
            actions.push(Action::Refresh);
        }
        let mouse = |button| ctx.input(|i| i.pointer.button_pressed(button));
        if pressed(Modifiers::ALT, Key::ArrowLeft) || mouse(PointerButton::Extra1) {
            actions.push(Action::Back);
        }
        if pressed(Modifiers::ALT, Key::ArrowRight) || mouse(PointerButton::Extra2) {
            actions.push(Action::Forward);
        }
        if pressed(Modifiers::ALT, Key::ArrowUp) {
            actions.push(Action::Up);
        }

        // Everything below belongs to the file list.
        if self.address.is_some() || menu_open || self.tab().rename.is_some() {
            return;
        }
        let env = self.env.clone();
        let tab = self.tab();
        if ctx.input(|i| i.key_pressed(Key::Escape)) && tab.params.is_filtered() {
            tab.params.filter.clear();
            tab.params.kind = None;
            tab.update_view(&env);
        }
        let page = tab.page as isize;
        // With Shift the selection grows instead of moving.
        let extend = ctx.input(|i| i.modifiers.shift);
        for (key, down) in [(Key::ArrowUp, false), (Key::ArrowDown, true)] {
            if pressed(Modifiers::NONE, key) {
                tab.move_line(down, extend);
            }
        }
        for (key, delta) in [(Key::PageUp, -page), (Key::PageDown, page)] {
            if pressed(Modifiers::NONE, key) {
                tab.move_by(delta, extend);
            }
        }
        if ctx.input(|i| i.key_pressed(Key::Enter) && i.modifiers.is_none()) {
            match tab.cursor.filter(|&id| tab.is_selected(id)) {
                Some(id) => actions.push(Action::Open(id)),
                None => tab.move_by(0, false),
            }
        }
        if typing {
            return;
        }
        const CTRL_SHIFT: Modifiers = Modifiers::CTRL.plus(Modifiers::SHIFT);
        for (modifiers, key, command) in [
            (Modifiers::CTRL, Key::A, Command::SelectAll),
            (CTRL_SHIFT, Key::C, Command::CopyPath),
            (CTRL_SHIFT, Key::N, Command::NewFolder),
            (Modifiers::CTRL, Key::Z, Command::Undo),
            (Modifiers::ALT, Key::Enter, Command::Properties),
            (Modifiers::NONE, Key::F2, Command::Rename),
            (Modifiers::NONE, Key::Delete, Command::Delete),
        ] {
            if pressed(modifiers, key) {
                actions.push(Action::Do(command));
            }
        }
        for event in ctx.input(|i| i.events.clone()) {
            match event {
                Event::Copy => actions.push(Action::Do(Command::Copy)),
                Event::Cut => actions.push(Action::Do(Command::Cut)),
                _ => {}
            }
        }
        for (key, delta) in [
            (Key::ArrowLeft, -1),
            (Key::ArrowRight, 1),
            (Key::Home, isize::MIN + 1),
            (Key::End, isize::MAX),
        ] {
            if pressed(Modifiers::NONE, key) {
                tab.move_by(delta, extend);
            }
        }
        if pressed(Modifiers::NONE, Key::Space) {
            self.open_preview();
            return;
        }
        if pressed(Modifiers::NONE, Key::Backspace) {
            actions.push(Action::Back);
        }
        let typed = ctx.input(|i| {
            i.events.iter().any(|e| matches!(e, Event::Text(t) if !t.trim().is_empty()))
        });
        if typed {
            // The filter box is drawn later in this frame and picks the text up itself.
            self.focus_filter(ctx);
        }
    }

    fn focus_filter(&mut self, ctx: &egui::Context) {
        let tab = self.tab();
        let (id, end) = (filter_id(tab.id), tab.params.filter.chars().count());
        ctx.memory_mut(|m| m.request_focus(id));
        set_cursor(ctx, id, end, end);
    }
}

/// Between the toolbar and the files while something is typed in the search box:
/// offers to search subfolders, and shows how far that is.
fn search_bar(ui: &mut Ui, tab: &Tab, actions: &mut Vec<Action>) {
    if tab.search.is_none() && !tab.can_search() {
        return;
    }
    let frame = Frame::new().fill(theme::colors().panel).inner_margin(Margin::symmetric(14, 5));
    Panel::top("search bar").frame(frame).show(ui, |ui| {
        ui.horizontal(|ui| {
            let button = |text| egui::Button::new(text).fill(theme::colors().raised).corner_radius(6.0);
            let Some(search) = &tab.search else {
                ui.label(RichText::new("Showing matches in this folder only").color(theme::WEAK));
                if ui.add(button("Search subfolders")).on_hover_text("Enter").clicked() {
                    actions.push(Action::SearchSubfolders);
                }
                return;
            };
            let looked = search.looked.load(std::sync::atomic::Ordering::Relaxed);
            let looked = if looked == 1 { "1 folder".into() } else { format!("{} folders", format_count(looked)) };
            let found = tab.folder.entries.len();
            if tab.searching() {
                ui.label(format!("Searching… {looked} so far, {} found", format_count(found)));
                if ui.add(button("Stop")).clicked() {
                    tab.stop_search();
                }
                ui.ctx().request_repaint_after(Duration::from_millis(200));
                return;
            }
            let stopped = search.stop.load(std::sync::atomic::Ordering::Relaxed);
            let end = match (found >= search::MOST, stopped) {
                (true, _) => ". There are more, type a longer name",
                (_, true) => ", then stopped",
                _ => "",
            };
            ui.label(format!("{} found in {looked}{end}", format_count(found)));
            if ui.add(button("Close search")).on_hover_text("Esc").clicked() {
                actions.push(Action::ClearSearch);
            }
        });
    });
}

pub(crate) fn filter_id(tab: u64) -> Id {
    Id::unique(("filter", tab))
}

pub(crate) fn set_cursor(ctx: &egui::Context, id: Id, from: usize, to: usize) {
    use egui::text::{CCursor, CCursorRange};
    let mut state = egui::text_edit::TextEditState::load(ctx, id).unwrap_or_default();
    state.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(from), CCursor::new(to))));
    state.store(ctx, id);
}

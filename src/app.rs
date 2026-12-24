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

use crate::fileops::{self, Job, NewKind, NoBin, Outcome, Undo};
use crate::folder::{ItemId, Loaded, SortBy, View};
use crate::menu::{Ability, Command};
use crate::network::{Device, Group, Network};
use crate::pages::{self, Page};
use crate::places::{self, Kind, Place, Probe, Status};
use crate::settings::Store;
use crate::shell::{self, Chosen, Progress, Shared, Sharing};
use crate::sidebar::{self, Sidebar, Source};
use crate::tab::{self, Defaults, Login, Tab, folder_label};
use crate::thumbs::Thumbs;
use crate::views::{self, Around, format_count};
use crate::window::{self, Shortcut};
use crate::{clipboard, devices, icons, theme, toolbar, winfs};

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
    /// Something outside may have changed this folder.
    Changed(PathBuf),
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
    focused: bool,
    looked: Instant,
    pub(crate) thumbs: Thumbs,
    pub(crate) tile: f32,
    /// The tab that is being dragged, and where in it the mouse holds it.
    pub(crate) drag_tab: Option<(u64, f32)>,
    /// Text of the address bar while it is being edited.
    pub(crate) address: Option<String>,
    pub(crate) focus_address: bool,
    pub(crate) undo: Vec<Undo>,
    /// File operations that are still running.
    pub(crate) jobs: usize,
    /// Asking whether to delete for good.
    pub(crate) confirm: Option<Confirm>,
    /// There are files on the clipboard.
    pub(crate) can_paste: bool,
    sharing: Option<Sharing>,
    notice: Option<(String, Instant)>,
    /// Files that were cut, as path keys, while the clipboard has this number.
    pub(crate) cut: (HashSet<String>, u32),
    /// Turned off in tests, so they never start other programs.
    pub(crate) launch_files: bool,
}

/// The question before something is deleted without the Recycle Bin.
pub(crate) struct Confirm {
    files: Vec<PathBuf>,
    /// Why the Recycle Bin cannot be used. `None`: Shift+Delete.
    reason: Option<NoBin>,
}

pub fn home() -> PathBuf {
    std::env::var_os("USERPROFILE").map_or_else(|| PathBuf::from("C:\\"), PathBuf::from)
}

impl FastFiles {
    pub fn new(ctx: &egui::Context, options: Options) -> Self {
        theme::apply(ctx);
        let (tx, rx) = crossbeam_channel::unbounded();
        let settings = Store::open(options.settings_file);
        let defaults = Defaults {
            downloads: options.live_places.then(places::downloads).flatten().map(|p| winfs::path_key(&p)),
            group_downloads: settings.data.group_downloads,
            group_folders: settings.data.group_folders,
        };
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
            focused: true,
            looked: Instant::now(),
            thumbs,
            tile: 150.0,
            drag_tab: None,
            address: None,
            focus_address: false,
            undo: Vec::new(),
            jobs: 0,
            confirm: None,
            can_paste: options.live_places && clipboard::has_files(),
            sharing: None,
            notice: None,
            cut: Default::default(),
            launch_files: true,
            env,
        };
        let paths = if options.paths.is_empty() { vec![home()] } else { options.paths };
        for path in paths {
            app.add_tab(path);
        }
        app.active = 0;
        app.sidebar.rebuild(&app.settings.data);
        app.reveal();
        app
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

    pub(crate) fn tab(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }

    fn add_tab(&mut self, path: PathBuf) {
        let mut tab = Tab::new(self.next_tab, path, &self.env);
        self.next_tab += 1;
        if let Some(current) = self.tabs.get(self.active) {
            tab.grid = current.grid;
        }
        self.tabs.push(tab);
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
            place: files && page.is_none() && !server,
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
        self.jobs += 1;
        let env = self.env.clone();
        let running = fileops::Running::new();
        std::thread::spawn(move || {
            // Without an owner window: that would tie this window to the thread
            // of the operation, and a slow drive could freeze it.
            let result = fileops::run(job, 0);
            drop(running);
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
            for tab in &mut self.tabs {
                if winfs::path_key(&tab.path) != key {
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
            for tab in self.tabs.iter_mut().filter(|t| Page::of(&t.path) == Some(Page::Gallery)) {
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
        if paths.is_empty() || !self.launch_files {
            return;
        }
        let tab = self.tab();
        // Copying must not download a file that is only in the cloud.
        let cloud_only = tab.selected().iter().any(|&id| tab.folder.entry(id).is_cloud_only());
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
            Action::SelectTab(index) => self.select_tab(index),
            Action::CloseTab(index) => {
                if self.tabs.len() > 1 {
                    self.tabs.remove(index);
                    if index < self.active || self.active == self.tabs.len() {
                        self.active -= 1;
                    }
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
                    Some(Page::Gallery) | None => {}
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

    fn open(&mut self, id: ItemId) {
        let folder = &self.tab().folder;
        let path = folder.open_path(id);
        if folder.entry(id).is_dir() {
            return self.act(Action::Navigate(path));
        }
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

    /// Draws one frame.
    pub fn draw(&mut self, ui: &mut Ui) {
        self.receive();
        self.thumbs.begin_frame(ui.ctx());
        let mut actions = Vec::new();
        self.keyboard(ui.ctx(), &mut actions);
        self.look_again(ui.ctx());

        let can = self.ability();
        let bar = |color| Frame::new().fill(color);
        Panel::top("title bar")
            .frame(bar(theme::TITLE))
            .exact_size(toolbar::TITLE_BAR)
            .show_separator_line(false)
            .show(ui, |ui| self.title_bar(ui, &mut actions));
        Panel::top("address row")
            .frame(bar(theme::PANEL))
            .exact_size(52.0)
            .show_separator_line(false)
            .show(ui, |ui| self.address_row(ui, &mut actions));
        Panel::top("command row")
            .frame(bar(theme::PANEL))
            .exact_size(44.0)
            .show(ui, |ui| self.command_row(ui, can, &mut actions));
        Panel::bottom("status")
            .frame(bar(theme::SIDE).inner_margin(Margin::symmetric(14, 5)))
            .show(ui, |ui| self.status(ui));
        let side = bar(theme::SIDE);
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
        egui::CentralPanel::default().frame(Frame::new().fill(theme::BACKGROUND)).show(ui, |ui| {
            self.contents(ui, can, &mut actions);
        });
        self.ask_forever(ui.ctx());

        self.thumbs.end_frame();
        for action in actions {
            self.act(action);
        }
    }

    fn selected_device(&self, page: Page) -> Option<(&Device, bool)> {
        let id = self.tabs[self.active].device.as_ref()?;
        match page {
            Page::Network => self.network.get(id),
            Page::ThisPc => {
                let device = self.media.iter().find(|d| d.id == *id)?;
                Some((self.network.like(device).unwrap_or(device), false))
            }
            Page::Gallery => None,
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
        let tab = self.tab();
        // Other programs may have changed the files in the meantime.
        if returned && !tab.loading && tab.error.is_none() && Page::of(&tab.path).is_none() {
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
                let cancel = ui.add(egui::Button::new("Cancel").fill(theme::RAISED).corner_radius(6.0));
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
                Page::Gallery => {}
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
        let around = Around { pinned: &self.sidebar.pinned, cut: &self.cut.0, can };
        if tab.order.is_empty() && tab.groups.is_empty() {
            views::background(ui, tab, around, actions);
            if tab.loading {
                // Most folders load faster than this, so nothing flickers.
                let wait = Duration::from_millis(150);
                let waited = tab.started.elapsed();
                if waited > wait {
                    let text = sidebar::waiting_text(&tab.path, waited);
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
            views::grid(ui, tab, &mut self.thumbs, self.tile, around, actions);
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
        window::set_typing(typing || asking);
        if asking {
            return;
        }
        let menu_open = egui::Popup::is_any_open(ctx);
        let pressed = |modifiers: Modifiers, key: Key| {
            ctx.input_mut(|i| i.consume_key(modifiers, key))
        };

        if pressed(Modifiers::CTRL, Key::T) {
            actions.push(Action::NewTab(home()));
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

pub(crate) fn filter_id(tab: u64) -> Id {
    Id::unique(("filter", tab))
}

pub(crate) fn set_cursor(ctx: &egui::Context, id: Id, from: usize, to: usize) {
    use egui::text::{CCursor, CCursorRange};
    let mut state = egui::text_edit::TextEditState::load(ctx, id).unwrap_or_default();
    state.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(from), CCursor::new(to))));
    state.store(ctx, id);
}

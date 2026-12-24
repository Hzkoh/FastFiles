//! The window: tabs, toolbar, tree, status bar, and the wiring between them.

use std::io;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use eframe::egui::{
    self, Align, Event, Frame, Id, Key, Layout, Margin, Modifiers, Panel, PointerButton,
    RichText, ScrollArea, Sense, TextEdit, Ui, vec2,
};

use crate::folder::{ItemId, Loaded, SortBy, View};
use crate::network::{Device, Group, Network};
use crate::pages::{self, Page};
use crate::places::{self, Kind, Place, Probe, Status};
use crate::settings::Store;
use crate::sidebar::{self, Sidebar, Source};
use crate::tab::{self, Login, Tab, folder_label};
use crate::thumbs::Thumbs;
use crate::views::{self, format_count};
use crate::window::{self, Shortcut};
use crate::{clipboard, devices, icons, theme, winfs};

/// Results of background work, sent to the UI thread.
pub enum Msg {
    Folder { tab: u64, load_gen: u64, result: io::Result<Loaded> },
    View { tab: u64, view_gen: u64, view: View },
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
    /// A file that was opened turned out to be a link to a folder.
    FollowLink { tab: u64, from: PathBuf, to: PathBuf },
}

/// What a background job needs to report back.
#[derive(Clone)]
pub struct Env {
    ctx: egui::Context,
    tx: Sender<Msg>,
}

impl Env {
    pub fn send(&self, msg: Msg) {
        // Fails only while the app is closing.
        let _ = self.tx.send(msg);
        self.ctx.request_repaint();
    }
}

/// Collected while drawing and carried out afterwards.
#[derive(Debug)]
pub enum Action {
    Navigate(PathBuf),
    NewTab(PathBuf),
    CloseTab(usize),
    Open(ItemId),
    Sort(SortBy),
    Back,
    Forward,
    Up,
    Refresh,
    Copy,
    Cut,
    CopyPath,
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
    tile: f32,
    show_sidebar: bool,
    show_details: bool,
    /// Text of the address bar while it is being edited.
    address: Option<String>,
    focus_address: bool,
    notice: Option<(String, Instant)>,
    /// Files that were cut, as path keys, while the clipboard has this number.
    pub(crate) cut: (HashSet<String>, u32),
    /// Turned off in tests, so they never start other programs.
    pub(crate) launch_files: bool,
}

pub fn home() -> PathBuf {
    std::env::var_os("USERPROFILE").map_or_else(|| PathBuf::from("C:\\"), PathBuf::from)
}

impl FastFiles {
    pub fn new(ctx: &egui::Context, options: Options) -> Self {
        theme::apply(ctx);
        let (tx, rx) = crossbeam_channel::unbounded();
        let env = Env { ctx: ctx.clone(), tx };
        let mut sidebar = Sidebar::new(options.live_places);
        let settings = Store::open(options.settings_file);
        sidebar.load(&settings.data, &env);
        if options.live_places {
            let env = env.clone();
            let folders = env.clone();
            devices::watch(move || env.send(Msg::DrivesChanged));
            std::thread::spawn(move || folders.send(Msg::KnownFolders(places::known_folders())));
        }
        icons::set_yellow_folders(ctx, settings.data.yellow_folders);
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
            thumbs: Thumbs::new(ctx),
            tile: 150.0,
            show_sidebar: true,
            show_details: true,
            address: None,
            focus_address: false,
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

    fn reveal(&mut self) {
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
            Shortcut::ClipboardChanged if clipboard::number() != self.cut.1 => self.cut.0.clear(),
            _ => {}
        }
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
            Action::Copy => self.copy(false),
            Action::Cut => self.copy(true),
            Action::CopyPath => self.copy_path(),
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

        let bar = Frame::new().fill(theme::PANEL).inner_margin(Margin::symmetric(8, 6));
        let tabs = Frame::new().fill(theme::FIELD).inner_margin(Margin::symmetric(6, 4));
        Panel::top("tabs").frame(tabs).show(ui, |ui| self.tab_strip(ui, &mut actions));
        Panel::top("toolbar").frame(bar).show(ui, |ui| self.toolbar(ui, &mut actions));
        Panel::bottom("status").frame(bar).show(ui, |ui| self.status(ui));
        let side = Frame::new().fill(theme::PANEL);
        if self.show_sidebar {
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
        } else if self.show_details && page.is_none() {
            details.show(ui, |ui| {
                views::details(ui, &self.tabs[self.active], &mut self.thumbs);
            });
        }
        egui::CentralPanel::default().frame(Frame::new().fill(theme::BACKGROUND)).show(ui, |ui| {
            self.contents(ui, &mut actions);
        });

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
    }

    fn contents(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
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
        if tab.order.is_empty() {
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
            } else if !tab.params.filter.is_empty() {
                message(ui, "Nothing matches the filter");
            } else if Page::of(&tab.path) == Some(Page::Gallery) {
                message(ui, "No photos or videos in your Pictures and Videos folders");
            } else {
                message(ui, "This folder is empty");
            }
            return;
        }
        if tab.grid {
            views::grid(ui, tab, &mut self.thumbs, self.tile, &self.sidebar.pinned, actions);
        } else {
            views::list(ui, tab, &self.sidebar.pinned, actions);
        }
    }

    fn tab_strip(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let mut select = None;
        ScrollArea::horizontal().auto_shrink([false, true]).show(ui, |ui| {
            ui.horizontal(|ui| {
                for (i, tab) in self.tabs.iter().enumerate() {
                    let active = i == self.active;
                    let fill = if active { theme::PANEL } else { theme::FIELD };
                    let name = self.sidebar.name_of(&tab.path).map(String::from);
                    let mut title = name.unwrap_or_else(|| tab.title());
                    if title.chars().count() > 24 {
                        title = title.chars().take(23).chain(['…']).collect();
                    }
                    let text = if active { RichText::new(title) } else { RichText::new(title).weak() };
                    let response = ui
                        .add(egui::Button::new(text).fill(fill).min_size(vec2(90.0, 26.0)))
                        .on_hover_text(tab.path.to_string_lossy());
                    if response.clicked() {
                        select = Some(i);
                    }
                    if response.middle_clicked() {
                        actions.push(Action::CloseTab(i));
                    }
                    ui.spacing_mut().item_spacing.x = 1.0;
                    if self.tabs.len() > 1
                        && ui
                            .add(egui::Button::new(RichText::new("✕").size(10.0).weak()).frame(false))
                            .on_hover_text("Close tab (Ctrl+W)")
                            .clicked()
                    {
                        actions.push(Action::CloseTab(i));
                    }
                    ui.add_space(6.0);
                }
                if ui.button("+").on_hover_text("New tab (Ctrl+T)").clicked() {
                    actions.push(Action::NewTab(home()));
                }
            });
        });
        if let Some(index) = select {
            self.select_tab(index);
        }
    }

    fn toolbar(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let env = self.env.clone();
        ui.horizontal(|ui| {
            let tab = &self.tabs[self.active];
            let mut button = |ui: &mut Ui, enabled: bool, icon: &str, tip: &str, action: Action| {
                let button = egui::Button::new(RichText::new(icon).size(15.0));
                if ui.add_enabled(enabled, button).on_hover_text(tip).clicked() {
                    actions.push(action);
                }
            };
            button(ui, tab.can_go_back(), "←", "Back (Alt+Left)", Action::Back);
            button(ui, tab.can_go_forward(), "→", "Forward (Alt+Right)", Action::Forward);
            let above = winfs::parent(&tab.path).is_some() || Page::above(&tab.path).is_some();
            button(ui, above, "↑", "Up (Alt+Up)", Action::Up);
            button(ui, true, "⟳", "Refresh (F5)", Action::Refresh);

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.menu_button("View", |ui| {
                    ui.checkbox(&mut self.show_sidebar, "Sidebar");
                    let follow = ui.checkbox(&mut self.settings.data.follow, "Open sidebar to current folder");
                    if follow.changed() {
                        self.reveal();
                        self.settings.save();
                    }
                    ui.checkbox(&mut self.show_details, "Details pane");
                    let yellow = &mut self.settings.data.yellow_folders;
                    if ui.checkbox(yellow, "Yellow folders").changed() {
                        icons::set_yellow_folders(ui.ctx(), *yellow);
                        self.settings.save();
                    }
                    let tab = &mut self.tabs[self.active];
                    if ui.checkbox(&mut tab.params.show_hidden, "Hidden files").changed() {
                        tab.update_view(&env);
                    }
                    ui.separator();
                    ui.weak("Sort by");
                    for sort in SortBy::ALL {
                        let active = tab.params.sort == sort;
                        let arrow = if tab.params.descending { "▼" } else { "▲" };
                        let text = format!("{} {}", sort.label(), if active { arrow } else { "" });
                        if ui.selectable_label(active, text).clicked() {
                            actions.push(Action::Sort(sort));
                        }
                    }
                });
                let tab = &mut self.tabs[self.active];
                if Page::of_cards(&tab.path).is_none() {
                    ui.selectable_value(&mut tab.grid, true, "Grid");
                    ui.selectable_value(&mut tab.grid, false, "List");
                    if tab.grid {
                        ui.spacing_mut().slider_width = 80.0;
                        ui.add(egui::Slider::new(&mut self.tile, 90.0..=260.0).show_value(false))
                            .on_hover_text("Thumbnail size");
                    }
                    if ui
                        .toggle_value(&mut tab.params.group_sequences, "Sequences")
                        .on_hover_text("Show numbered images as one item")
                        .changed()
                    {
                        tab.update_view(&env);
                    }
                }
                let filter = TextEdit::singleline(&mut tab.params.filter)
                    .id(filter_id(tab.id))
                    .hint_text("Filter (just type)")
                    .desired_width(170.0)
                    .margin(Margin::symmetric(8, 5));
                if ui.add(filter).changed() {
                    tab.update_view(&env);
                }
                self.address_bar(ui, actions);
            });
        });
    }

    fn address_bar(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let size = vec2(ui.available_width(), 28.0);
        let Some(text) = &mut self.address else {
            let (rect, bar) = ui.allocate_exact_size(size, Sense::click());
            bar.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::Button, true, "Address bar")
            });
            ui.painter().rect_filled(rect, 4.0, theme::FIELD);
            let tab = &self.tabs[self.active];
            // Long paths leave some room on the right, to click for editing.
            let mut crumbs = rect.shrink2(vec2(6.0, 2.0));
            crumbs.max.x -= 40.0;
            let inner = egui::UiBuilder::new()
                .max_rect(crumbs)
                .layout(Layout::left_to_right(Align::Center));
            ui.scope_builder(inner, |ui| {
                ScrollArea::horizontal()
                    .id_salt("crumbs")
                    .stick_to_right(true)
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.spacing_mut().button_padding = vec2(5.0, 2.0);
                        for (i, part) in winfs::trail(&tab.path).into_iter().enumerate() {
                            if i > 0 {
                                ui.weak("›");
                            }
                            let crumb = egui::Button::new(folder_label(&part)).frame_when_inactive(false);
                            if ui.add(crumb).clicked() {
                                actions.push(Action::Navigate(part));
                            }
                        }
                    });
            });
            if bar.clicked() {
                self.edit_address();
            }
            return;
        };

        let id = Id::unique("address");
        let edit = TextEdit::singleline(text).id(id).margin(Margin::symmetric(8, 5));
        let response = ui.add_sized(size, edit);
        if std::mem::take(&mut self.focus_address) {
            response.request_focus();
            let end = text.chars().count();
            set_cursor(ui.ctx(), id, 0, end);
        } else if response.lost_focus() {
            if ui.input(|i| i.key_pressed(Key::Enter))
                && let Some(path) =
                    Page::named(text).map(Page::path).or_else(|| winfs::parse_typed_path(text))
            {
                actions.push(Action::Navigate(path));
            }
            self.address = None;
        }
    }

    fn edit_address(&mut self) {
        let path = &self.tab().path;
        let page = Page::of(path).map(|page| page.title().to_owned());
        self.address = Some(page.unwrap_or_else(|| path.to_string_lossy().into_owned()));
        self.focus_address = true;
        self.env.ctx.request_repaint();
    }

    fn status(&mut self, ui: &mut Ui) {
        let tab = &self.tabs[self.active];
        ui.horizontal(|ui| {
            let (files, shown) = (tab.folder.entries.len(), tab.order.len());
            let page = Page::of_cards(&tab.path);
            let mut text = if let Some(page) = page {
                match page {
                    Page::ThisPc => format!("{} drives and locations", self.sidebar.drives().len() + self.media.len()),
                    Page::Network if self.network.count() == 1 => "1 device".into(),
                    Page::Network => format!("{} devices", format_count(self.network.count())),
                    Page::Gallery => String::new(),
                }
            } else if tab.params.filter.is_empty() {
                format!("{} files and folders", format_count(files))
            } else {
                format!("{} matches in {}", format_count(shown), format_count(files))
            };
            let sequences = tab.folder.sequences.len();
            if sequences > 0 {
                text += &format!("  ·  {} sequences", format_count(sequences));
            }
            if tab.folder.hidden > 0 && !tab.params.show_hidden {
                text += &format!("  ·  {} hidden", format_count(tab.folder.hidden));
            }
            ui.weak(text);
            if let Some((notice, since)) = &self.notice {
                if since.elapsed() < Duration::from_secs(8) {
                    ui.colored_label(theme::WARN, notice);
                    ui.ctx().request_repaint_after(Duration::from_secs(1));
                } else {
                    self.notice = None;
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if tab.loading {
                    ui.weak("Loading…");
                } else if let Some(stats) = tab.stats {
                    let ms = stats.total().as_secs_f64() * 1000.0;
                    ui.weak(format!("Loaded in {ms:.1} ms"));
                }
            });
        });
    }

    fn keyboard(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let typing = ctx.text_edit_focused();
        window::set_typing(typing);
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
        if self.address.is_some() || menu_open {
            return;
        }
        let env = self.env.clone();
        let tab = self.tab();
        if ctx.input(|i| i.key_pressed(Key::Escape)) && !tab.params.filter.is_empty() {
            tab.params.filter.clear();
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
        if pressed(Modifiers::CTRL, Key::A) {
            tab.select_all();
        }
        if pressed(Modifiers::CTRL | Modifiers::SHIFT, Key::C) {
            actions.push(Action::CopyPath);
        }
        for event in ctx.input(|i| i.events.clone()) {
            match event {
                Event::Copy => actions.push(Action::Copy),
                Event::Cut => actions.push(Action::Cut),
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

fn filter_id(tab: u64) -> Id {
    Id::unique(("filter", tab))
}

fn set_cursor(ctx: &egui::Context, id: Id, from: usize, to: usize) {
    use egui::text::{CCursor, CCursorRange};
    let mut state = egui::text_edit::TextEditState::load(ctx, id).unwrap_or_default();
    state.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(from), CCursor::new(to))));
    state.store(ctx, id);
}

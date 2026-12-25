//! The sidebar: Home, cloud folders, Quick access, This PC, Network and Linux.
//!
//! Each source is read on its own thread, so one that hangs (a dead NAS, a
//! stuck sync program) never holds up the others or the window. What does not
//! answer in time is shown as "Offline", and corrected if it answers later.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui::{self, Id, Rect, ScrollArea, Sense, pos2, vec2};

use crate::app::{Action, Env, Msg};
use crate::icons::{self, Icon};
use crate::network;
use crate::pages::Page;
use crate::places::{self, Kind, Place, Probe, Status};
use crate::settings::Settings;
use crate::winfs::path_key;
use crate::menu;
use crate::{drag, folder, tab, theme, views, winfs};

/// After this long without an answer, a place counts as offline.
pub const TIMEOUT: Duration = Duration::from_secs(8);
/// The first look into a distro has to boot Linux.
pub const WSL_TIMEOUT: Duration = Duration::from_secs(40);
/// A thread stuck for this long is given up on, and the place asked again.
const STUCK: Duration = Duration::from_secs(90);
const ROW: f32 = 27.0;
const HEADER: f32 = 34.0;
const ICON: f32 = 18.0;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Section {
    Top,
    QuickAccess,
    ThisPc,
    Network,
    Linux,
}

impl Section {
    fn title(self) -> &'static str {
        match self {
            Self::Top => "",
            Self::QuickAccess => "Quick access",
            Self::ThisPc => "This PC",
            Self::Network => "Network",
            Self::Linux => "Linux",
        }
    }

    /// What a click on the title opens. The others only open and close.
    fn page(self) -> Option<Page> {
        match self {
            Self::ThisPc => Some(Page::ThisPc),
            Self::Network => Some(Page::Network),
            _ => None,
        }
    }
}

/// One background question to Windows.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Source {
    Top,
    Cloud,
    WindowsPins,
    Music,
    ThisPc,
    Computers,
    Distros,
    /// Media servers for the This PC page.
    Media,
}

/// Everything except the network search, which waits until it is opened.
const AT_START: [Source; 6] = [
    Source::Top,
    Source::WindowsPins,
    Source::Music,
    Source::ThisPc,
    Source::Cloud,
    Source::Distros,
];

struct Check {
    since: Instant,
    running: bool,
    found: Option<Probe>,
}

/// A drive or network location, for the This PC page.
pub struct Drive {
    pub label: String,
    pub path: PathBuf,
    pub key: String,
    pub kind: Kind,
    pub icon: Icon,
    pub space: Option<winfs::Space>,
    pub offline: bool,
    /// Asked, and no answer yet.
    pub checking: bool,
}

enum Children {
    Loading(Instant),
    Ready(Vec<String>),
    Failed(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RowKind {
    Header,
    Item(Kind),
    /// A message below a section or an opened folder.
    Note,
}

struct Row {
    kind: RowKind,
    section: Section,
    label: String,
    path: PathBuf,
    key: String,
    icon: Icon,
    depth: usize,
    expandable: bool,
    top: f32,
}

#[derive(Default)]
pub struct Sidebar {
    /// Off in tests, which provide their own places.
    live: bool,
    found: HashMap<Source, Vec<Place>>,
    asked: HashMap<Source, Instant>,
    checks: HashMap<String, Check>,
    children: HashMap<String, Children>,
    expanded: HashSet<(Section, String)>,
    /// Not saved: the network is only searched after a click.
    network_open: bool,
    rows: Vec<Row>,
    height: f32,
    /// Keys of everything in Quick access.
    pub pinned: HashSet<String>,
    /// The row that was clicked last, in case a folder is listed twice.
    clicked: Option<(Section, String)>,
    /// A folder to open the sidebar down to, once its drive is known.
    reveal: Option<PathBuf>,
    scroll_to_current: bool,
}

impl Sidebar {
    pub fn new(live: bool) -> Self {
        Self { live, ..Default::default() }
    }

    pub fn load(&mut self, settings: &Settings, env: &Env) {
        self.probe_own_pins(settings, env);
        for source in AT_START {
            self.ask(source, env);
        }
    }

    /// Looks again at everything that can change while the app is open.
    pub fn refresh(&mut self, settings: &Settings, env: &Env) {
        self.children.retain(|_, c| !matches!(c, Children::Failed(_)));
        self.load(settings, env);
        if self.network_open {
            self.ask(Source::Computers, env);
        }
    }

    pub fn ask(&mut self, source: Source, env: &Env) {
        let busy = self.asked.get(&source).is_some_and(|since| since.elapsed() < STUCK);
        if !self.live || busy {
            return;
        }
        self.asked.insert(source, Instant::now());
        let env = env.clone();
        std::thread::spawn(move || {
            let places = match source {
                Source::Top => places::top(),
                Source::Cloud => places::cloud(),
                Source::Music => places::music().into_iter().collect(),
                Source::ThisPc => places::this_pc(),
                Source::Computers => {
                    env.send(Msg::DeviceSearch { done: false });
                    network::discover(|device| env.send(Msg::Device(device)));
                    return env.send(Msg::DeviceSearch { done: true });
                }
                Source::Media => return env.send(Msg::Media(network::media_servers())),
                Source::Distros => places::distros(),
                Source::WindowsPins => match places::windows_pins() {
                    Ok(pins) => pins,
                    Err(error) => {
                        env.send(Msg::Notice(format!("Could not read the Windows pins: {error}")));
                        Vec::new()
                    }
                },
            };
            env.send(Msg::Places { source, places, done: true });
        });
    }

    /// For the sources that do not end in `set_places`.
    pub fn answered(&mut self, source: Source) {
        self.asked.remove(&source);
    }

    /// `done` is false while more places of this kind may follow.
    pub fn set_places(&mut self, source: Source, places: Vec<Place>, done: bool, settings: &Settings, env: &Env) {
        if done {
            self.asked.remove(&source);
        }
        if source == Source::ThisPc {
            let now: HashSet<String> = places.iter().map(|p| path_key(&p.path)).collect();
            let before = self.found.get(&source).into_iter().flatten();
            for gone in before.map(|p| path_key(&p.path)).filter(|key| !now.contains(key)) {
                self.checks.remove(&gone);
                self.children.retain(|key, _| !is_inside(key, &gone));
                self.expanded.retain(|(_, key)| !is_inside(key, &gone));
            }
        }
        for place in &places {
            // Pinned network folders can be offline too. Everything else in
            // these lists is local, and WSL must not be touched.
            if source == Source::ThisPc || (source == Source::WindowsPins && winfs::is_network(&place.path)) {
                self.probe(place, env);
            }
        }
        self.found.insert(source, places);
        self.rebuild(settings);
        self.try_reveal(settings, env);
    }

    fn probe_own_pins(&mut self, settings: &Settings, env: &Env) {
        for path in settings.pins.iter().filter(|p| winfs::is_network(p)) {
            self.probe(&Place::new("", path, Kind::Network), env);
        }
    }

    pub fn probe(&mut self, place: &Place, env: &Env) {
        let key = path_key(&place.path);
        let check =
            self.checks.entry(key.clone()).or_insert(Check { since: Instant::now(), running: false, found: None });
        if !self.live || (check.running && check.since.elapsed() < STUCK) {
            return;
        }
        check.running = true;
        check.since = Instant::now();
        let (place, env) = (place.clone(), env.clone());
        std::thread::spawn(move || env.send(Msg::Probed { key, probe: places::probe(&place) }));
    }

    pub fn set_probe(&mut self, key: String, probe: Probe, settings: &Settings) {
        self.checks.insert(key, Check { since: Instant::now(), running: false, found: Some(probe) });
        self.rebuild(settings);
    }

    fn status(&self, key: &str) -> Option<Status> {
        let check = self.checks.get(key)?;
        if check.running && check.since.elapsed() > TIMEOUT {
            return Some(Status::Offline);
        }
        check.found.as_ref().map(|probe| probe.status.clone())
    }

    /// Offline itself, or inside a drive or share that is.
    pub fn is_offline(&self, key: &str) -> bool {
        self.checks.keys().any(|root| is_inside(key, root) && self.status(root) == Some(Status::Offline))
    }

    /// Everything under This PC, for its page.
    pub fn drives(&self) -> Vec<Drive> {
        let places = self.found.get(&Source::ThisPc).into_iter().flatten();
        places
            .filter_map(|place| {
                let key = path_key(&place.path);
                let status = self.status(&key);
                if status == Some(Status::NoMedia) {
                    return None;
                }
                let found = self.checks.get(&key).and_then(|c| c.found.as_ref());
                Some(Drive {
                    path: place.path.clone(),
                    kind: place.kind,
                    icon: self.icon(place, &key),
                    space: found.and_then(|f| f.space),
                    offline: status == Some(Status::Offline),
                    checking: status.is_none(),
                    label: match status {
                        Some(Status::Online(Some(name))) => name,
                        _ => place.label.clone(),
                    },
                    key,
                })
            })
            .collect()
    }

    /// Quick access, for the Home page.
    pub fn quick_cards(&self, settings: &Settings) -> Vec<Drive> {
        let card = |place: Place| {
            let key = path_key(&place.path);
            let offline = self.is_offline(&key);
            let Place { label, path, kind, icon } = place;
            Drive { label, path, key, kind, icon, space: None, offline, checking: false }
        };
        self.quick_access(settings).into_iter().map(card).collect()
    }

    fn icon(&self, place: &Place, key: &str) -> Icon {
        let usb = self.checks.get(key).and_then(|c| c.found.as_ref()).is_some_and(|f| f.usb);
        if usb && place.icon == Icon::Drive { Icon::DriveUsb } else { place.icon }
    }

    pub fn set_children(&mut self, path: &Path, result: Result<Vec<String>, String>, settings: &Settings) {
        let children = match result {
            Ok(names) => Children::Ready(names),
            Err(error) => Children::Failed(error),
        };
        self.children.insert(path_key(path), children);
        self.rebuild(settings);
    }

    /// Reads a folder's children again after it was refreshed.
    pub fn reload(&mut self, path: &Path, env: &Env) {
        if self.children.contains_key(&path_key(path)) {
            load_children(path, env);
        }
    }

    fn expand(&mut self, section: Section, path: &Path, env: &Env) {
        let key = path_key(path);
        if !matches!(self.children.get(&key), Some(Children::Loading(_) | Children::Ready(_))) {
            self.children.insert(key.clone(), Children::Loading(Instant::now()));
            load_children(path, env);
        }
        self.expanded.insert((section, key));
    }

    /// The current folder changed.
    pub fn follow(&mut self, path: &Path, settings: &Settings, env: &Env) {
        self.reveal = settings.follow.then(|| path.to_path_buf());
        self.try_reveal(settings, env);
    }

    fn try_reveal(&mut self, settings: &Settings, env: &Env) {
        let Some(path) = self.reveal.clone() else { return };
        let key = path_key(&path);
        for (section, source) in [(Section::ThisPc, Source::ThisPc), (Section::Linux, Source::Distros)] {
            let places = self.found.get(&source).into_iter().flatten();
            let root = places.map(|p| path_key(&p.path)).filter(|root| is_inside(&key, root)).max_by_key(String::len);
            let Some(root) = root else { continue };
            for folder in winfs::trail(&path) {
                let folder_key = path_key(&folder);
                if folder_key != key && is_inside(&folder_key, &root) {
                    self.expand(section, &folder, env);
                }
            }
            self.reveal = None;
            self.scroll_to_current = true;
            self.rebuild(settings);
            return;
        }
    }

    /// Windows pins and Music, without what was unpinned here, then our own pins.
    fn quick_access(&self, settings: &Settings) -> Vec<Place> {
        let hidden: HashSet<String> = settings.unpinned.iter().map(|p| path_key(p)).collect();
        let own = settings.pins.iter().map(|p| Place::new(tab::folder_label(p), p, Kind::Folder));
        let mut seen = HashSet::new();
        [Source::WindowsPins, Source::Music]
            .iter()
            .filter_map(|source| self.found.get(source))
            .flatten()
            .filter(|p| !hidden.contains(&path_key(&p.path)))
            .cloned()
            .chain(own)
            .filter(|p| seen.insert(path_key(&p.path)))
            .collect()
    }

    pub fn pin(&mut self, path: &Path, settings: &mut Settings, env: &Env) {
        let key = path_key(path);
        settings.unpinned.retain(|p| path_key(p) != key);
        let from_windows = [Source::WindowsPins, Source::Music]
            .iter()
            .filter_map(|source| self.found.get(source))
            .flatten()
            .any(|p| path_key(&p.path) == key);
        if !from_windows && !settings.pins.iter().any(|p| path_key(p) == key) {
            settings.pins.push(path.to_path_buf());
        }
        self.probe_own_pins(settings, env);
        self.rebuild(settings);
    }

    /// Only changes FastFiles. A Windows pin is hidden here and stays in Windows.
    pub fn unpin(&mut self, path: &Path, settings: &mut Settings) {
        let key = path_key(path);
        settings.pins.retain(|p| path_key(p) != key);
        if !settings.unpinned.iter().any(|p| path_key(p) == key) {
            let windows = [Source::WindowsPins, Source::Music].iter().filter_map(|s| self.found.get(s));
            if windows.flatten().any(|p| path_key(&p.path) == key) {
                settings.unpinned.push(path.to_path_buf());
            }
        }
        self.rebuild(settings);
    }

    /// The name of a drive, share, cloud folder or distro. Its folder name can
    /// be meaningless: Synology Drive lives in a folder called "1".
    pub fn name_of(&self, path: &Path) -> Option<&str> {
        self.named_row(path).map(|row| row.label.as_str())
    }

    pub fn icon_of(&self, path: &Path) -> Option<Icon> {
        self.named_row(path).map(|row| row.icon)
    }

    fn named_row(&self, path: &Path) -> Option<&Row> {
        let key = path_key(path);
        let named = |r: &&Row| {
            r.depth == 0 && r.key == key && !matches!(r.section, Section::Top | Section::QuickAccess)
                || r.kind == RowKind::Item(Kind::Cloud) && r.key == key
        };
        self.rows.iter().find(named)
    }

    fn is_open(&self, section: Section, settings: &Settings) -> bool {
        match section {
            Section::Top => true,
            Section::Network => self.network_open,
            _ => !settings.collapsed.iter().any(|title| title == section.title()),
        }
    }

    pub fn rebuild(&mut self, settings: &Settings) {
        let get = |source| self.found.get(&source).cloned().unwrap_or_default();
        let quick = self.quick_access(settings);
        self.pinned = quick.iter().map(|p| path_key(&p.path)).collect();
        let sections = [
            (Section::Top, [get(Source::Top), get(Source::Cloud)].concat()),
            (Section::QuickAccess, quick),
            (Section::ThisPc, get(Source::ThisPc)),
            (Section::Network, get(Source::Computers)),
            (Section::Linux, get(Source::Distros)),
        ];

        let mut rows: Vec<Row> = Vec::new();
        let mut y = 4.0;
        let mut push = |mut row: Row| {
            row.top = y;
            y += if row.kind == RowKind::Header { HEADER } else { ROW };
            rows.push(row);
        };
        let plain = |kind, section, depth| Row {
            kind,
            section,
            label: String::new(),
            path: PathBuf::new(),
            key: String::new(),
            icon: Icon::Folder,
            depth,
            expandable: false,
            top: 0.0,
        };

        for (section, places) in sections {
            // No Linux installed: no section.
            if section == Section::Linux && places.is_empty() {
                continue;
            }
            if section != Section::Top {
                let path = section.page().map(Page::path).unwrap_or_default();
                let key = path_key(&path);
                push(Row {
                    label: section.title().into(),
                    path,
                    key,
                    ..plain(RowKind::Header, section, 0)
                });
            }
            if !self.is_open(section, settings) {
                continue;
            }
            let empty = places.is_empty() && section != Section::Top;
            // An explicit stack: folders can be nested deeper than is safe to recurse into.
            let mut stack: Vec<(Place, usize)> = places.into_iter().rev().map(|p| (p, 0)).collect();
            while let Some((place, depth)) = stack.pop() {
                let key = path_key(&place.path);
                let status = if depth == 0 { self.status(&key) } else { None };
                if status == Some(Status::NoMedia) {
                    continue;
                }
                let children = self.children.get(&key);
                let can_open = section != Section::QuickAccess && !matches!(place.kind, Kind::Home | Kind::Gallery);
                let open = can_open && self.expanded.contains(&(section, key.clone()));
                let icon = self.icon(&place, &key);
                let label = match status {
                    Some(Status::Online(Some(name))) => name,
                    _ => place.label,
                };
                push(Row {
                    kind: RowKind::Item(place.kind),
                    section,
                    label,
                    path: place.path.clone(),
                    key: key.clone(),
                    icon,
                    depth,
                    expandable: can_open && !matches!(children, Some(Children::Ready(c)) if c.is_empty()),
                    top: 0.0,
                });
                match children {
                    Some(Children::Ready(names)) if open => {
                        // Directly below a computer are its shared folders.
                        let shares = place.kind == Kind::Computer;
                        let icon = if shares { Icon::FolderNetwork } else { Icon::Folder };
                        stack.extend(names.iter().rev().map(|name| {
                            let child = Place::new(name, place.path.join(name), Kind::Folder);
                            (Place { icon, ..child }, depth + 1)
                        }));
                    }
                    Some(Children::Loading(_) | Children::Failed(_)) if open => {
                        push(Row { key, path: place.path, ..plain(RowKind::Note, section, depth + 1) });
                    }
                    _ => {}
                }
            }
            let searching = section == Section::Network && self.asked.contains_key(&Source::Computers);
            if empty || searching {
                push(plain(RowKind::Note, section, 0));
            }
        }
        self.rows = rows;
        self.height = y + 8.0;
    }

    /// The text of a message row. Changes with time, so it is made while drawing.
    fn note(&self, row: &Row) -> String {
        if !row.key.is_empty() {
            return match self.children.get(&row.key) {
                Some(Children::Failed(error)) => error.clone(),
                Some(Children::Loading(since)) => waiting_text(&row.path, since.elapsed()).into(),
                _ => String::new(),
            };
        }
        let source = match row.section {
            Section::QuickAccess => Source::WindowsPins,
            Section::Network => Source::Computers,
            _ => Source::ThisPc,
        };
        match (self.asked.get(&source), row.section) {
            (Some(_), Section::Network) => "Searching…",
            (Some(since), _) if since.elapsed() > TIMEOUT => "Windows is not answering",
            (Some(_), _) => "Loading…",
            (None, Section::Network) => "No computers found",
            (None, _) => "Nothing here",
        }
        .into()
    }

    /// Exactly one row stands for the current folder: the one that was clicked,
    /// else the first that matches, else the closest folder above it.
    fn current_row(&self, current: &str) -> Option<usize> {
        let is_page = |r: &Row| r.kind == RowKind::Header && !r.key.is_empty() && r.key == current;
        if let Some(page) = self.rows.iter().position(is_page) {
            return Some(page);
        }
        let items = || self.rows.iter().enumerate().filter(|(_, r)| matches!(r.kind, RowKind::Item(_)));
        let clicked = self.clicked.as_ref().filter(|(_, key)| key == current);
        items()
            .find(|(_, r)| clicked.is_some_and(|(section, key)| *section == r.section && *key == r.key))
            .or_else(|| items().find(|(_, r)| r.key == current))
            .or_else(|| {
                // `rev` because the last of equals wins, and the first should.
                // Home and Gallery are places of their own, not parents.
                let parent = |r: &Row| !matches!(r.kind, RowKind::Item(Kind::Home | Kind::Gallery));
                let above: Vec<_> =
                    items().filter(|(_, r)| parent(r) && is_inside(current, &r.key)).collect();
                above.into_iter().rev().max_by_key(|(_, r)| r.key.len())
            })
            .map(|(i, _)| i)
    }

    /// When a wait runs out and its row must change, counted from now.
    fn next_change(&self) -> Option<Duration> {
        let checks = self.checks.values().filter(|c| c.running).map(|c| (c.since, TIMEOUT));
        let asked = self.asked.values().map(|since| (*since, TIMEOUT));
        let children = self.children.iter().filter_map(|(key, c)| match c {
            Children::Loading(since) => Some((*since, timeout_for(Path::new(key)))),
            _ => None,
        });
        checks
            .chain(asked)
            .chain(children)
            .filter_map(|(since, limit)| limit.checked_sub(since.elapsed()))
            .min()
            .map(|wait| wait + Duration::from_millis(50))
    }

    pub fn show(&mut self, ui: &mut egui::Ui, current: &Path, settings: &mut Settings, env: &Env, actions: &mut Vec<Action>) {
        if let Some(wait) = self.next_change() {
            ui.ctx().request_repaint_after(wait);
        }
        let current = self.current_row(&path_key(current));
        let mut toggle = None;
        ScrollArea::vertical().id_salt("sidebar").auto_shrink(false).show_viewport(ui, |ui, view| {
            let (left, top) = (ui.max_rect().left(), ui.max_rect().top());
            let width = ui.available_width();
            ui.set_height(self.height);
            let row_rect = |row: &Row| {
                let height = if row.kind == RowKind::Header { HEADER } else { ROW };
                Rect::from_min_size(pos2(left, top + row.top), vec2(width, height))
            };
            if std::mem::take(&mut self.scroll_to_current)
                && let Some(i) = current
            {
                ui.scroll_to_rect(row_rect(&self.rows[i]), None);
            }

            let first = self.rows.partition_point(|r| r.top + HEADER < view.top());
            let last = self.rows.partition_point(|r| r.top < view.bottom());
            for (i, row) in self.rows.iter().enumerate().take(last).skip(first) {
                let rect = row_rect(row);
                match row.kind {
                    RowKind::Header => {
                        let open = self.is_open(row.section, settings);
                        match draw_header(ui, rect, row, open, current == Some(i)) {
                            Click::None => {}
                            Click::Arrow => toggle = Some(i),
                            Click::Open => actions.push(Action::Navigate(row.path.clone())),
                        }
                    }
                    RowKind::Note => {
                        let x = rect.left() + 32.0 + row.depth as f32 * 14.0;
                        let (y, width) = (rect.center().y, rect.right() - x - 8.0);
                        let text = self.note(row);
                        if views::text_elided(ui, x, y, width, &text, 12.0, theme::WEAK) {
                            let note = ui.interact(rect, Id::unique(("note", i)), Sense::hover());
                            theme::tooltip_right(&note, &text);
                        }
                    }
                    RowKind::Item(_) => {
                        let offline = self.is_offline(&row.key);
                        let open = self.expanded.contains(&(row.section, row.key.clone()));
                        let pinned = self.pinned.contains(&row.key);
                        let state = ItemState { selected: current == Some(i), offline, open, pinned };
                        match draw_item(ui, rect, row, state, actions) {
                            Click::None => {}
                            Click::Arrow => toggle = Some(i),
                            Click::Open => {
                                self.clicked = Some((row.section, row.key.clone()));
                                actions.push(Action::Navigate(row.path.clone()));
                            }
                        }
                    }
                }
            }
        });
        if let Some(i) = toggle {
            self.toggle(i, settings, env, actions);
        }
    }

    fn toggle(&mut self, i: usize, settings: &mut Settings, env: &Env, actions: &mut Vec<Action>) {
        let (kind, section, path) = (self.rows[i].kind, self.rows[i].section, self.rows[i].path.clone());
        if kind != RowKind::Header {
            if !self.expanded.remove(&(section, path_key(&path))) {
                self.expand(section, &path, env);
            }
        } else if section == Section::Network {
            self.network_open = !self.network_open;
            if self.network_open {
                self.ask(Source::Computers, env);
            }
        } else {
            let title = section.title();
            if self.is_open(section, settings) {
                settings.collapsed.push(title.into());
            } else {
                settings.collapsed.retain(|t| t != title);
            }
            actions.push(Action::SaveSettings);
        }
        self.rebuild(settings);
    }

    /// Section titles, items and messages from top to bottom.
    #[cfg(test)]
    pub fn labels(&self) -> Vec<String> {
        self.rows
            .iter()
            .map(|r| match r.kind {
                RowKind::Header => format!("[{}]", r.label),
                RowKind::Note => format!("({})", self.note(r)),
                RowKind::Item(_) if self.is_offline(&r.key) => format!("{} OFFLINE", r.label),
                RowKind::Item(_) => r.label.clone(),
            })
            .collect()
    }

    #[cfg(test)]
    pub fn highlighted(&self, current: &Path) -> Option<(Section, String)> {
        self.current_row(&path_key(current)).map(|i| (self.rows[i].section, self.rows[i].label.clone()))
    }

    /// Pretends that a check started a while ago and never came back.
    #[cfg(test)]
    pub fn stall(&mut self, key: &str, ago: Duration) {
        let since = Instant::now().checked_sub(ago).unwrap();
        self.checks.insert(key.into(), Check { since, running: true, found: None });
    }
}

/// `key` is `root` or something below it. Both come from `path_key`.
pub fn is_inside(key: &str, root: &str) -> bool {
    key.strip_prefix(root)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('\\') || root.ends_with('\\'))
}

pub fn timeout_for(path: &Path) -> Duration {
    if winfs::is_wsl(path) { WSL_TIMEOUT } else { TIMEOUT }
}

/// What to say about a folder that has not answered yet.
pub fn waiting_text(path: &Path, waited: Duration) -> &'static str {
    match (waited > timeout_for(path), winfs::is_wsl(path)) {
        (true, _) => "Offline",
        (false, true) if waited > Duration::from_secs(1) => "Starting Linux…",
        _ => "Loading…",
    }
}

fn load_children(path: &Path, env: &Env) {
    // Tests answer for their made-up computers themselves.
    if cfg!(test) && winfs::server_of(path).is_some() {
        return;
    }
    let (path, env) = (path.to_path_buf(), env.clone());
    std::thread::spawn(move || {
        let result = folder::subfolders(&path).map_err(|error| tab::describe(&error));
        env.send(Msg::Subfolders { path, result });
    });
}

fn draw_header(ui: &egui::Ui, rect: Rect, row: &Row, open: bool, selected: bool) -> Click {
    let area = rect.with_min_y(rect.top() + HEADER - ROW);
    let response = ui.interact(area, Id::unique(("section", row.section)), Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::Button, true, selected, &row.label)
    });
    let line = rect.top() + (HEADER - ROW) / 2.0;
    ui.painter().hline(rect.x_range().shrink(10.0), line, egui::Stroke::new(1.0, theme::colors().line));
    theme::row_background(ui, area.shrink2(vec2(4.0, 1.0)), selected, response.hovered());
    let y = area.center().y;
    theme::arrow(ui.painter(), pos2(rect.left() + 16.0, y), open);
    let mut left = rect.left() + 28.0;
    let mut color = theme::WEAK;
    if let Some(page) = row.section.page() {
        let icon = Rect::from_center_size(pos2(left + 7.0, y), vec2(ICON, ICON));
        icons::paint(ui, icon, if page == Page::ThisPc { Icon::ThisPc } else { Icon::Network }, 1.0);
        left = icon.right() + 8.0;
        color = theme::TEXT;
    }
    views::text_elided(ui, left, y, rect.right() - left - 8.0, &row.label, 12.5, color);
    let on_arrow = response.interact_pointer_pos().is_some_and(|p| p.x < rect.left() + 26.0);
    match response.clicked() {
        false => Click::None,
        // Titles without a page of their own react as a whole.
        true if on_arrow || row.section.page().is_none() => Click::Arrow,
        true => Click::Open,
    }
}

struct ItemState {
    selected: bool,
    offline: bool,
    open: bool,
    pinned: bool,
}

enum Click {
    None,
    Arrow,
    Open,
}

fn draw_item(ui: &egui::Ui, rect: Rect, row: &Row, state: ItemState, actions: &mut Vec<Action>) -> Click {
    let response = ui.interact(rect, Id::unique(("place", row.section, &row.key)), Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::Button, true, state.selected, &row.label)
    });
    theme::row_background(ui, rect.shrink2(vec2(4.0, 1.0)), state.selected, response.hovered());
    drag::zone(&response, &row.path);

    let y = rect.center().y;
    let x = rect.left() + 8.0 + row.depth as f32 * 14.0;
    let has_arrow = row.expandable && !state.offline;
    if has_arrow {
        theme::arrow(ui.painter(), pos2(x + 8.0, y), state.open);
    }
    let icon = Rect::from_center_size(pos2(x + 27.0, y), vec2(ICON, ICON));
    let picture = if row.icon == Icon::Folder { icons::folder(ui, &row.path) } else { row.icon };
    icons::paint(ui, icon, picture, if state.offline { 0.45 } else { 1.0 });

    let mut right = rect.right() - 10.0;
    if state.offline {
        right = views::text_right(ui, right, y, "Offline", theme::WARN) - 6.0;
    }
    let color = if state.offline { theme::WEAK } else { theme::TEXT };
    let left = icon.right() + 8.0;
    let cut = views::text_elided(ui, left, y, right - left, &row.label, 13.0, color);

    response.context_menu(|ui| menu::for_place(ui, &row.path, state.pinned, actions));
    if response.middle_clicked() {
        actions.push(Action::NewTab(row.path.clone()));
    }
    let path = match Page::of(&row.path) {
        Some(page) => page.title().into(),
        None => row.path.to_string_lossy(),
    };
    let tip = if cut { format!("{}\n{path}", row.label) } else { path.into_owned() };
    theme::tooltip_right(&response, &tip);

    let on_arrow = response.interact_pointer_pos().is_some_and(|p| p.x < x + 18.0);
    match response.clicked() {
        false => Click::None,
        true if has_arrow && on_arrow => Click::Arrow,
        true => Click::Open,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inside() {
        assert!(is_inside(r"c:\a\b", r"c:\a"));
        assert!(is_inside(r"c:\a", r"c:\"));
        assert!(is_inside(r"c:\a", r"c:\a"));
        assert!(!is_inside(r"c:\ab", r"c:\a"));
        assert!(!is_inside(r"\\nas2\x", r"\\nas"));
    }

    #[test]
    fn waiting_messages() {
        let text = |path: &str, secs| waiting_text(Path::new(path), Duration::from_secs(secs));
        assert_eq!(text(r"\\nas\x", 2), "Loading…");
        assert_eq!(text(r"\\nas\x", 9), "Offline");
        assert_eq!(text(r"\\wsl.localhost\Ubuntu", 9), "Starting Linux…");
        assert_eq!(text(r"\\wsl.localhost\Ubuntu", 41), "Offline");
    }
}

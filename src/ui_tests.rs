//! Runs the real interface without a window, using simulated mouse and keyboard.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Event, Key, Modifiers, PointerButton, Pos2, RawInput, Rect, accesskit, pos2, vec2,
};

use crate::app::{Action, FastFiles, Msg, Options};
use crate::drag;
use crate::folder::{GroupBy, SortBy};
use crate::icons::Icon;
use crate::menu::Command;
use crate::network::{Group, test_device};
use crate::pages::Page;
use crate::places::{Kind, Place, Probe, Status};
use crate::settings::Store;
use crate::sidebar::{Section, Source};
use crate::tab::Login;
use crate::thumbs::{IconOf, Key as Load};
use crate::winfs::{self, path_key};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("fastfiles-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for sub in ["alpha", "alpha/inner", "beta"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        for file in ["readme.txt", "red.txt", "blue.txt", "alpha/deep.txt"] {
            std::fs::write(dir.join(file), file).unwrap();
        }
        for n in [1, 2, 3, 5] {
            let image = image::RgbImage::from_pixel(400, 200, image::Rgb([n * 40, 90, 200]));
            image.save(dir.join(format!("frame_{n:04}.png"))).unwrap();
        }
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
        let _ = std::fs::remove_file(settings_file(&self.0));
    }
}

/// Next to the test folder, not in it, so it does not show up in listings.
fn settings_file(dir: &Path) -> PathBuf {
    dir.with_extension("settings.json")
}

struct Ui {
    ctx: egui::Context,
    app: FastFiles,
    time: f64,
    width: f32,
    /// Label and position of everything on screen in the last frame.
    nodes: Vec<(String, Rect)>,
}

impl Ui {
    fn new(dir: &Path) -> Self {
        let options = Options {
            paths: vec![dir.to_path_buf()],
            settings_file: Some(settings_file(dir)),
            live_places: false,
            window: 0,
            restore: false,
            at: None,
            read_only: false,
        };
        Self::with(options)
    }

    fn with(options: Options) -> Self {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = FastFiles::new(&ctx, options);
        app.launch_files = false;
        let mut ui = Self { ctx, app, time: 0.0, width: 1280.0, nodes: Vec::new() };
        ui.settle();
        ui
    }

    fn frame(&mut self, events: Vec<Event>) {
        self.time += 0.016;
        let mut input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(self.width, 800.0))),
            time: Some(self.time),
            focused: true,
            events,
            ..Default::default()
        };
        self.app.before_frame(&self.ctx, &mut input);
        let mut output = self.ctx.run_ui(input, |ui| self.app.draw(ui));
        // Nothing is drawn here, so the images are not needed.
        output.textures_delta.clear();
        if let Some(update) = output.platform_output.accesskit_update {
            self.nodes = update
                .nodes
                .iter()
                .filter_map(|(_, node): &(_, accesskit::Node)| {
                    let b = node.bounds()?;
                    let label = node.label().or(node.value())?.to_owned();
                    let min = pos2(b.x0 as f32, b.y0 as f32);
                    Some((label, Rect::from_min_max(min, pos2(b.x1 as f32, b.y1 as f32))))
                })
                .collect();
        }
    }

    /// Runs frames until background work is done and drawn.
    fn settle(&mut self) {
        self.wait_for(|app| !app.tab().loading && !app.tab().view_pending());
        self.frame(vec![]);
        self.frame(vec![]);
    }

    fn wait_for(&mut self, done: impl Fn(&mut FastFiles) -> bool) {
        let start = Instant::now();
        loop {
            self.frame(vec![]);
            if done(&mut self.app) {
                return;
            }
            assert!(start.elapsed() < Duration::from_secs(10), "timed out");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn key(&mut self, modifiers: Modifiers, key: Key) {
        for pressed in [true, false] {
            let event = Event::Key { key, physical_key: None, pressed, repeat: false, modifiers };
            self.frame(vec![Event::ModifiersChanged(modifiers), event]);
        }
        self.frame(vec![Event::ModifiersChanged(Modifiers::NONE)]);
        self.settle();
    }

    fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            self.frame(vec![Event::Text(c.into())]);
        }
        self.settle();
    }

    /// Clicks the right-most item with this label (the tree is on the left).
    fn click(&mut self, label: &str, times: usize) {
        let found = self.nodes.iter().filter(|(l, _)| l == label);
        let rect = found
            .max_by(|a, b| a.1.left().total_cmp(&b.1.left()))
            .unwrap_or_else(|| panic!("{label:?} is not on screen: {:?}", self.nodes))
            .1;
        self.click_at(rect.center(), times);
    }

    fn click_at(&mut self, pos: Pos2, times: usize) {
        self.frame(vec![Event::PointerMoved(pos)]);
        for _ in 0..times {
            for pressed in [true, false] {
                let button = PointerButton::Primary;
                let modifiers = Modifiers::NONE;
                self.frame(vec![Event::PointerButton { pos, button, pressed, modifiers }]);
            }
        }
        self.settle();
    }

    fn rows(&mut self) -> Vec<String> {
        let tab = self.app.tab();
        tab.order.iter().map(|&id| tab.folder.entry(id).name.clone()).collect()
    }

    fn path(&mut self) -> PathBuf {
        self.app.tab().path.clone()
    }

    fn selected(&mut self) -> Option<String> {
        let tab = self.app.tab();
        tab.single().map(|id| tab.folder.entry(id).name.clone())
    }
}

#[test]
fn browse_with_mouse_and_history() {
    let dir = TempDir::new("browse");
    let mut ui = Ui::new(&dir.0);
    assert_eq!(
        ui.rows(),
        ["alpha", "beta", "blue.txt", "frame_0001-0005.png", "readme.txt", "red.txt"]
    );
    ui.click("alpha", 2);
    assert_eq!(ui.path(), dir.0.join("alpha"));
    assert_eq!(ui.rows(), ["inner", "deep.txt"]);

    ui.key(Modifiers::ALT, Key::ArrowLeft);
    assert_eq!(ui.path(), dir.0);
    // The folder you came out of is selected.
    assert_eq!(ui.selected().as_deref(), Some("alpha"));
    ui.key(Modifiers::ALT, Key::ArrowRight);
    assert_eq!(ui.path(), dir.0.join("alpha"));
    ui.key(Modifiers::ALT, Key::ArrowUp);
    assert_eq!(ui.path(), dir.0);
    ui.click("Back", 1);
    assert_eq!(ui.path(), dir.0.join("alpha"));

    // Breadcrumb of the parent folder.
    let name = dir.0.file_name().unwrap().to_string_lossy().into_owned();
    ui.click(&name, 1);
    assert_eq!(ui.path(), dir.0);
}

#[test]
fn keyboard_selection_and_open() {
    let dir = TempDir::new("keys");
    let mut ui = Ui::new(&dir.0);
    ui.key(Modifiers::NONE, Key::ArrowDown);
    assert_eq!(ui.selected().as_deref(), Some("alpha"));
    ui.key(Modifiers::NONE, Key::End);
    assert_eq!(ui.selected().as_deref(), Some("red.txt"));
    ui.key(Modifiers::NONE, Key::Home);
    ui.key(Modifiers::NONE, Key::ArrowDown);
    ui.key(Modifiers::NONE, Key::Enter);
    assert_eq!(ui.path(), dir.0.join("beta"));
    ui.key(Modifiers::NONE, Key::Backspace);
    assert_eq!(ui.path(), dir.0);
}

#[test]
fn typing_filters() {
    let dir = TempDir::new("filter");
    let mut ui = Ui::new(&dir.0);
    ui.type_text("red");
    assert_eq!(ui.app.tab().params.filter, "red");
    assert_eq!(ui.rows(), ["red.txt"]);
    ui.key(Modifiers::NONE, Key::Escape);
    assert_eq!(ui.app.tab().params.filter, "");
    assert_eq!(ui.rows().len(), 6);
    ui.type_text("blue");
    assert_eq!(ui.app.tab().params.filter, "blue");
    assert_eq!(ui.rows(), ["blue.txt"]);
    // Backspace edits the filter instead of going back.
    ui.key(Modifiers::NONE, Key::Backspace);
    assert_eq!(ui.app.tab().params.filter, "blu");
    assert_eq!(ui.path(), dir.0);
}

#[test]
fn sorting_and_sequences() {
    let dir = TempDir::new("sort");
    let mut ui = Ui::new(&dir.0);
    ui.click("Name", 1);
    assert_eq!(ui.rows()[..3], ["beta", "alpha", "red.txt"]);
    ui.click("Name", 1);
    assert_eq!(ui.rows()[..3], ["alpha", "beta", "blue.txt"]);

    ui.click("frame_0001-0005.png", 1);
    let shown = |ui: &Ui, text: &str| ui.nodes.iter().any(|(label, _)| label == text);
    assert!(shown(&ui, "Missing frames: 1"));
    assert!(shown(&ui, "0004"));

    ui.click("Sequences", 1);
    assert_eq!(ui.rows().iter().filter(|n| n.starts_with("frame_")).count(), 4);
}

#[test]
fn address_bar() {
    let dir = TempDir::new("address");
    let mut ui = Ui::new(&dir.0);
    ui.key(Modifiers::CTRL, Key::L);
    // The old path is selected, so typing replaces it.
    ui.type_text(&dir.0.join("beta").to_string_lossy());
    ui.key(Modifiers::NONE, Key::Enter);
    assert_eq!(ui.path(), dir.0.join("beta"));
    assert!(ui.rows().is_empty());

    // Even when the breadcrumbs fill the bar, its right end can be clicked.
    let bar = ui.nodes.iter().find(|(label, _)| label == "Address bar").unwrap().1;
    ui.click_at(bar.right_center() - vec2(15.0, 0.0), 1);
    ui.type_text(r"C:\does not exist 4711");
    ui.key(Modifiers::NONE, Key::Enter);
    assert_eq!(ui.app.tab().error.as_deref(), Some("This folder does not exist."));
    ui.key(Modifiers::ALT, Key::ArrowLeft);
    assert_eq!(ui.path(), dir.0.join("beta"));
    assert_eq!(ui.app.tab().error, None);
}

#[test]
fn tabs_are_independent() {
    let dir = TempDir::new("tabs");
    let mut ui = Ui::new(&dir.0);
    ui.type_text("red");
    ui.key(Modifiers::CTRL, Key::T);
    assert_eq!((ui.app.tabs.len(), ui.app.active), (2, 1));
    assert_eq!(ui.app.tab().params.filter, "");
    ui.key(Modifiers::CTRL, Key::Tab);
    assert_eq!(ui.path(), dir.0);
    assert_eq!(ui.rows(), ["red.txt"]);
    ui.key(Modifiers::CTRL, Key::W);
    assert_eq!((ui.app.tabs.len(), ui.app.active), (1, 0));
    // The last tab stays.
    ui.key(Modifiers::CTRL, Key::W);
    assert_eq!(ui.app.tabs.len(), 1);
}

#[test]
fn grid_loads_thumbnails() {
    let dir = TempDir::new("grid");
    let mut ui = Ui::new(&dir.0);
    ui.click("Sequences", 1);
    ui.click("Grid", 1);
    ui.wait_for(|app| app.thumbs.ready_count() == 4);
    ui.key(Modifiers::NONE, Key::ArrowDown);
    ui.key(Modifiers::NONE, Key::ArrowRight);
    assert_eq!(ui.selected().as_deref(), Some("beta"));
}

impl Ui {
    fn places(&mut self, source: Source, places: &[(&str, &Path, Kind)]) {
        let places = places.iter().map(|(label, path, kind)| Place::new(*label, *path, *kind)).collect();
        self.app.env.send(Msg::Places { source, places, done: true });
        self.settle();
    }

    fn click_right(&mut self, label: &str) {
        let pos = self.nodes.iter().find(|(l, _)| l == label).unwrap().1.center();
        self.frame(vec![Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            let (button, modifiers) = (PointerButton::Secondary, Modifiers::NONE);
            self.frame(vec![Event::PointerButton { pos, button, pressed, modifiers }]);
        }
        self.settle();
    }

    /// The arrow in front of a sidebar item.
    fn click_arrow(&mut self, label: &str) {
        let row = self.in_sidebar(label);
        self.click_at(row.left_center() + vec2(14.0, 0.0), 1);
    }

    fn in_sidebar(&self, label: &str) -> Rect {
        let found = self.nodes.iter().find(|(l, r)| l == label && r.left() < 200.0 && r.top() > 145.0);
        found.unwrap_or_else(|| panic!("{label:?} is not in the sidebar: {:?}", self.nodes)).1
    }

    fn shows(&self, text: &str) -> bool {
        self.nodes.iter().any(|(label, _)| label == text)
    }

    fn send(&mut self, msgs: Vec<Msg>) {
        for msg in msgs {
            self.app.env.send(msg);
        }
        self.settle();
    }

    fn sidebar(&self) -> Vec<String> {
        self.app.sidebar.labels()
    }
}

#[test]
fn sidebar_sections_collapse_and_are_remembered() {
    let dir = TempDir::new("sections");
    let mut ui = Ui::new(&dir.0);
    ui.places(Source::Top, &[("Home", &dir.0, Kind::Home)]);
    ui.places(Source::ThisPc, &[("Local Disk (Q:)", Path::new("Q:\\"), Kind::Drive)]);
    let distro = Path::new(r"\\wsl.localhost\Distro");
    assert!(!ui.sidebar().contains(&"[Linux]".into()));
    ui.places(Source::Distros, &[("Distro", distro, Kind::Linux)]);
    assert_eq!(
        ui.sidebar(),
        ["Home", "[Quick access]", "(Nothing here)", "[This PC]", "Local Disk (Q:)", "[Network]", "[Linux]", "Distro"]
    );
    // Network is closed until its arrow is clicked.
    ui.click_arrow("Network");
    assert!(ui.sidebar().contains(&"(No computers found)".into()));

    ui.click_arrow("This PC");
    // The arrow does not open the page.
    assert_eq!(ui.path(), dir.0);
    assert!(!ui.sidebar().contains(&"Local Disk (Q:)".into()));
    drop(ui);
    let saved = Store::open(Some(settings_file(&dir.0))).data.clone();
    assert_eq!(saved.collapsed, ["This PC"]);

    // A new start keeps This PC closed, and closes Network again.
    let mut ui = Ui::new(&dir.0);
    ui.places(Source::ThisPc, &[("Local Disk (Q:)", Path::new("Q:\\"), Kind::Drive)]);
    assert_eq!(ui.sidebar(), ["[Quick access]", "(Nothing here)", "[This PC]", "[Network]"]);
}

#[test]
fn pin_and_unpin() {
    let dir = TempDir::new("pins");
    let mut ui = Ui::new(&dir.0);
    let (red, music) = (dir.0.join("Red Pin"), dir.0.join("Music"));
    ui.places(Source::WindowsPins, &[("Red Pin", &red, Kind::Folder), ("Music", &music, Kind::Folder)]);
    // Music is also pinned in Windows here, and must not appear twice.
    ui.places(Source::Music, &[("Music", &music, Kind::Folder)]);
    let quick = |ui: &Ui| {
        let labels = ui.sidebar();
        labels.into_iter().skip(1).take_while(|l| l != "[This PC]").collect::<Vec<_>>()
    };
    assert_eq!(quick(&ui), ["Red Pin", "Music"]);

    ui.click_right("alpha");
    ui.click("Pin to Quick access", 1);
    assert_eq!(quick(&ui), ["Red Pin", "Music", "alpha"]);
    ui.click_right("Red Pin");
    ui.click("Unpin from Quick access", 1);
    assert_eq!(quick(&ui), ["Music", "alpha"]);
    drop(ui);

    let saved = Store::open(Some(settings_file(&dir.0))).data.clone();
    assert_eq!((saved.pins, saved.unpinned), (vec![dir.0.join("alpha")], vec![red.clone()]));

    // Both survive a restart, and pinning again brings the Windows pin back.
    let mut ui = Ui::new(&dir.0);
    ui.places(Source::WindowsPins, &[("Red Pin", &red, Kind::Folder)]);
    assert_eq!(quick(&ui), ["alpha"]);
    ui.app.act(crate::app::Action::Pin(red));
    ui.settle();
    assert_eq!(quick(&ui), ["Red Pin", "alpha"]);
    ui.app.act(crate::app::Action::Unpin(dir.0.join("alpha")));
    assert_eq!(quick(&ui), ["Red Pin"]);
}

#[test]
fn drives_come_go_and_go_offline() {
    let dir = TempDir::new("drives");
    let mut ui = Ui::new(&dir.0);
    let (usb, nas) = (Path::new("Q:\\"), Path::new(r"\\nas\media"));
    ui.places(Source::ThisPc, &[("USB Drive (Q:)", usb, Kind::Drive), ("NAS", nas, Kind::Network)]);
    ui.app.env.send(Msg::Probed { key: path_key(usb), probe: Status::Online(Some("Stick (Q:)".into())).into() });
    ui.settle();
    assert_eq!(ui.sidebar()[2..5], ["[This PC]", "Stick (Q:)", "NAS"]);

    // No answer yet is not offline. No answer for a while is.
    ui.app.sidebar.stall(&path_key(nas), Duration::from_secs(2));
    assert_eq!(ui.sidebar()[4], "NAS");
    ui.app.sidebar.stall(&path_key(nas), Duration::from_secs(9));
    assert_eq!(ui.sidebar()[4], "NAS OFFLINE");
    // A late answer corrects it.
    ui.app.env.send(Msg::Probed { key: path_key(nas), probe: Status::Online(None).into() });
    ui.settle();
    assert_eq!(ui.sidebar()[4], "NAS");

    // An empty card reader is hidden, and a removed drive disappears.
    ui.app.env.send(Msg::Probed { key: path_key(usb), probe: Status::NoMedia.into() });
    ui.settle();
    assert_eq!(ui.sidebar()[2..4], ["[This PC]", "NAS"]);
    ui.places(Source::ThisPc, &[("NAS", nas, Kind::Network)]);
    assert_eq!(ui.sidebar()[2..4], ["[This PC]", "NAS"]);
}

#[test]
fn one_highlight_and_expanding() {
    let dir = TempDir::new("highlight");
    let mut ui = Ui::new(&dir.0);
    let alpha = dir.0.join("alpha");
    ui.places(Source::WindowsPins, &[("Pinned alpha", &alpha, Kind::Folder)]);
    ui.places(Source::ThisPc, &[("Root", &dir.0, Kind::Drive)]);
    let current = |ui: &mut Ui| {
        let path = ui.path();
        ui.app.sidebar.highlighted(&path)
    };
    // Not Home, although the folder is inside it too.
    ui.places(Source::Top, &[("Home", dir.0.parent().unwrap(), Kind::Home)]);
    assert_eq!(current(&mut ui), Some((Section::ThisPc, "Root".into())));

    // The arrow opens the drive without leaving the current folder.
    let root = ui.nodes.iter().find(|(l, r)| l == "Root" && r.top() > 145.0).unwrap().1;
    ui.click_at(root.left_center() + vec2(16.0, 0.0), 1);
    ui.wait_for(|app| app.sidebar.labels().contains(&"beta".into()));
    ui.settle();
    assert_eq!(ui.path(), dir.0);

    // The same folder is listed twice. The one that was clicked is highlighted.
    let nodes = ui.nodes.clone();
    let left = |label: &str| {
        nodes.iter().filter(|(l, r)| l == label && r.left() < 200.0 && r.top() > 145.0).map(|n| n.1).next().unwrap()
    };
    ui.click_at(left("alpha").center(), 1);
    assert_eq!(ui.path(), alpha);
    assert_eq!(current(&mut ui), Some((Section::ThisPc, "alpha".into())));
    ui.click_at(left("Pinned alpha").center(), 1);
    assert_eq!(current(&mut ui), Some((Section::QuickAccess, "Pinned alpha".into())));

    // A folder that is not in the sidebar highlights the closest one above it.
    ui.app.act(crate::app::Action::Navigate(alpha.join("inner")));
    ui.settle();
    assert_eq!(current(&mut ui), Some((Section::QuickAccess, "Pinned alpha".into())));
}

#[test]
fn sidebar_can_follow_the_current_folder() {
    let dir = TempDir::new("follow");
    let mut ui = Ui::new(&dir.0.join("alpha").join("inner"));
    ui.places(Source::ThisPc, &[("Root", &dir.0, Kind::Drive)]);
    assert!(!ui.sidebar().contains(&"inner".into()));
    ui.click("View", 1);
    ui.click("Open sidebar to current folder", 1);
    ui.wait_for(|app| app.sidebar.labels().contains(&"inner".into()));
    let _ = std::fs::remove_file(settings_file(&dir.0.join("alpha").join("inner")));
}

#[test]
fn shortcuts_to_folders_open_here() {
    let dir = TempDir::new("links");
    let target = dir.0.join("alpha");
    crate::places::make_shortcut(&dir.0.join("My Drive.lnk"), &target);
    let mut ui = Ui::new(&dir.0);
    ui.click("My Drive.lnk", 2);
    ui.wait_for(|app| app.tab().path == target);
    ui.settle();
    assert_eq!(ui.rows(), ["inner", "deep.txt"]);
    ui.key(Modifiers::ALT, Key::ArrowLeft);
    // A normal file goes nowhere.
    ui.click("readme.txt", 2);
    std::thread::sleep(Duration::from_millis(50));
    ui.settle();
    assert_eq!(ui.path(), dir.0);
}

#[test]
fn refresh_keeps_selection() {
    let dir = TempDir::new("refresh");
    let mut ui = Ui::new(&dir.0);
    ui.click("red.txt", 1);
    std::fs::write(dir.0.join("a new file.txt"), "x").unwrap();
    ui.key(Modifiers::NONE, Key::F5);
    assert!(ui.rows().contains(&"a new file.txt".into()));
    assert_eq!(ui.selected().as_deref(), Some("red.txt"));
}

#[test]
fn this_pc_page() {
    let dir = TempDir::new("thispc");
    let mut ui = Ui::new(&dir.0);
    let (disk, nas) = (Path::new("Q:\\"), Path::new(r"\\nas\media"));
    ui.places(Source::ThisPc, &[("Local Disk (Q:)", disk, Kind::Drive), ("NAS", nas, Kind::Network)]);
    const GB: u64 = 1 << 30;
    let space = Some(winfs::Space { free: 56 * GB, total: 930 * GB });
    let status = Status::Online(Some("Films (Q:)".into()));
    let speaker = test_device(r"::{X}\uuid:A1_MS", "Kitchen", Group::Media, "10.0.0.5", None);
    ui.send(vec![
        Msg::Probed { key: path_key(disk), probe: Probe { status, space, usb: true } },
        Msg::Probed { key: path_key(nas), probe: Status::Offline.into() },
        Msg::Media(vec![speaker]),
    ]);

    // The name opens the page, and only that is highlighted.
    ui.click_at(ui.in_sidebar("This PC").center(), 1);
    let page = Page::ThisPc.path();
    assert_eq!(ui.path(), page);
    assert_eq!(ui.app.sidebar.highlighted(&page).unwrap().1, "This PC");
    let drives = ui.app.sidebar.drives();
    assert_eq!((drives[0].label.as_str(), drives[0].icon), ("Films (Q:)", Icon::DriveUsb));
    assert!(drives[0].space.unwrap().is_low());
    assert!(drives[1].offline);

    // A media device shows its details, a drive opens.
    ui.click("Kitchen", 1);
    assert_eq!(ui.path(), page);
    assert!(ui.shows("10.0.0.5"));
    assert!(ui.shows("Windows provides no web page for this device."));
    ui.click("Films (Q:)", 1);
    assert_eq!(ui.path(), disk);
    // One up from a drive is This PC again.
    ui.key(Modifiers::ALT, Key::ArrowUp);
    assert_eq!(ui.path(), page);
    // The address bar knows the page by its name.
    ui.app.act(Action::Navigate(dir.0.clone()));
    ui.settle();
    ui.key(Modifiers::CTRL, Key::L);
    ui.type_text("this pc");
    ui.key(Modifiers::NONE, Key::Enter);
    assert_eq!(ui.path(), page);
}

#[test]
fn network_page() {
    let dir = TempDir::new("network");
    let mut ui = Ui::new(&dir.0);
    ui.click_at(ui.in_sidebar("Network").center(), 1);
    assert_eq!(ui.path(), Page::Network.path());
    let web = Some("http://10.0.0.1/");
    let router = || Msg::Device(test_device("u:r", "Router X", Group::Infrastructure, "10.0.0.1", web));
    let tv = Msg::Device(test_device("u:t", "Bedroom TV", Group::Other, "10.0.0.3", None));
    let pc = || Msg::Device(test_device(r"\\pc", "PC", Group::Computers, "10.0.0.2", None));

    // Results show up while the search is still running.
    ui.send(vec![Msg::DeviceSearch { done: false }, router(), tv]);
    assert!(ui.shows("Router X") && ui.shows("Network infrastructure") && ui.shows("Searching…"));
    assert!(!ui.shows("Computers"));
    ui.send(vec![pc(), Msg::DeviceSearch { done: true }]);
    assert!(ui.shows("Computers") && !ui.shows("Searching…"));

    ui.click("Router X", 1);
    assert!(ui.shows("Open web page"));
    ui.click("Bedroom TV", 1);
    assert!(!ui.shows("Open web page"));

    // The next search does not find the TV and the computer.
    ui.send(vec![Msg::DeviceSearch { done: false }, router(), Msg::DeviceSearch { done: true }]);
    let offline = |ui: &Ui, group| ui.app.network.devices(group)[0].1;
    assert!(offline(&ui, Group::Other) && offline(&ui, Group::Computers));
    assert!(!offline(&ui, Group::Infrastructure));
    assert!(ui.shows("Offline"));
    ui.click_arrow("Network");
    assert!(ui.sidebar().contains(&"PC OFFLINE".into()));

    // Shares appear below the computer. Its arrow leaves the page open.
    ui.send(vec![Msg::DeviceSearch { done: false }, pc(), Msg::DeviceSearch { done: true }]);
    ui.click_arrow("PC");
    assert_eq!(ui.path(), Page::Network.path());
    let shares = Ok(vec!["films".into(), "music".into()]);
    ui.send(vec![Msg::Subfolders { path: r"\\pc".into(), result: shares }]);
    assert!(ui.sidebar().contains(&"films".into()));

    ui.type_text("router");
    assert!(ui.nodes.iter().filter(|(l, _)| l == "PC").count() == 1, "only in the sidebar");
}

#[test]
fn login_is_asked_once() {
    let dir = TempDir::new("login");
    let mut ui = Ui::new(&dir.0);
    let denied = |ui: &mut Ui| {
        let load_gen = ui.app.tab().load_number();
        let result = Err(std::io::Error::from_raw_os_error(1326));
        ui.send(vec![Msg::Folder { tab: 0, load_gen, result }]);
    };
    denied(&mut ui);
    // The tests start no other programs, so this only waits.
    assert_eq!(ui.app.tab().login, Login::Waiting);
    let path = dir.0.clone();
    ui.send(vec![Msg::SignedIn { path: path.clone(), result: Err(1223) }]);
    // Cancelled: nothing opens again by itself, but there is a button.
    assert_eq!(ui.app.tab().login, Login::Needed);
    denied(&mut ui);
    assert_eq!(ui.app.tab().login, Login::Needed);
    ui.click("Sign in", 1);
    assert_eq!(ui.app.tab().login, Login::Waiting);
    // Signed in: the folder loads.
    ui.send(vec![Msg::SignedIn { path, result: Ok(()) }]);
    assert_eq!(ui.app.tab().login, Login::No);
    assert_eq!(ui.rows().len(), 6);
}

#[test]
fn tooltip_waits_and_stays_beside_the_sidebar() {
    let dir = TempDir::new("tooltip");
    let mut ui = Ui::new(&dir.0);
    ui.places(Source::ThisPc, &[("Root", &dir.0, Kind::Drive), ("Next", Path::new("Q:\\"), Kind::Drive)]);
    let row = ui.in_sidebar("Root");
    let tip = dir.0.to_string_lossy().into_owned();
    ui.frame(vec![Event::PointerMoved(row.center())]);
    let mut waited = 0.0;
    while !ui.shows(&tip) {
        ui.frame(vec![]);
        waited += 0.016;
        assert!(waited < 2.0, "no tooltip");
    }
    assert!((0.65..0.85).contains(&waited), "after {waited} s");
    ui.frame(vec![]);
    let tip = ui.nodes.iter().find(|(l, _)| *l == tip).unwrap().1;
    assert!(tip.left() >= row.right(), "{tip:?} covers the sidebar {row:?}");
}

impl Ui {
    fn click_with(&mut self, label: &str, modifiers: Modifiers) {
        let pos = self.nodes.iter().rfind(|(l, r)| l == label && r.left() > 200.0).unwrap().1.center();
        self.frame(vec![Event::PointerMoved(pos), Event::ModifiersChanged(modifiers)]);
        for pressed in [true, false] {
            let button = PointerButton::Primary;
            self.frame(vec![Event::PointerButton { pos, button, pressed, modifiers }]);
        }
        self.frame(vec![Event::ModifiersChanged(Modifiers::NONE)]);
        self.settle();
    }

    fn all_selected(&mut self) -> Vec<String> {
        let tab = self.app.tab();
        tab.selected().iter().map(|&id| tab.folder.entry(id).name.clone()).collect()
    }
}

#[test]
fn selecting_several_items() {
    let dir = TempDir::new("several");
    let mut ui = Ui::new(&dir.0);
    ui.click("beta", 1);
    ui.click_with("readme.txt", Modifiers::SHIFT);
    assert_eq!(ui.all_selected(), ["beta", "blue.txt", "frame_0001-0005.png", "readme.txt"]);
    ui.click_with("blue.txt", Modifiers::COMMAND);
    ui.click_with("red.txt", Modifiers::COMMAND);
    assert_eq!(ui.all_selected(), ["beta", "frame_0001-0005.png", "readme.txt", "red.txt"]);
    assert!(ui.shows("4 items selected"));

    // A right-click on the selection keeps it.
    ui.click_right("readme.txt");
    assert_eq!(ui.all_selected().len(), 4);
    ui.key(Modifiers::NONE, Key::Escape);
    // It survives a refresh, but nothing hidden by the filter stays selected.
    ui.key(Modifiers::NONE, Key::F5);
    assert_eq!(ui.all_selected().len(), 4);
    ui.type_text("red");
    assert_eq!(ui.all_selected(), ["red.txt"]);
    ui.key(Modifiers::NONE, Key::Escape);

    ui.key(Modifiers::CTRL, Key::A);
    assert_eq!(ui.all_selected().len(), 6);
    ui.click("alpha", 1);
    ui.key(Modifiers::SHIFT, Key::ArrowDown);
    ui.key(Modifiers::SHIFT, Key::ArrowDown);
    assert_eq!(ui.all_selected(), ["alpha", "beta", "blue.txt"]);
    // Below the last row is empty space.
    ui.click_at(pos2(600.0, 600.0), 1);
    assert!(ui.all_selected().is_empty());
}

#[test]
fn gallery_collects_by_month() {
    let dir = TempDir::new("gallery");
    let stamp = |name: &str, days: u64| {
        let file = std::fs::File::options().write(true).open(dir.0.join(name)).unwrap();
        file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(days * 86_400 + 43_200)).unwrap();
    };
    std::fs::copy(dir.0.join("frame_0001.png"), dir.0.join("alpha").join("inner").join("deep.png")).unwrap();
    for (name, days) in [("frame_0001.png", 19_737), ("frame_0002.png", 19_738), ("frame_0003.png", 19_739)] {
        stamp(name, days); // January 2024
    }
    stamp("frame_0005.png", 19_797); // March 2024
    stamp("alpha/inner/deep.png", 19_798);
    *crate::gallery::TEST_FOLDERS.lock().unwrap() = vec![dir.0.clone()];

    let mut ui = Ui::new(&dir.0);
    ui.places(Source::Top, &[("Gallery", &Page::Gallery.path(), Kind::Gallery)]);
    ui.click_at(ui.in_sidebar("Gallery").center(), 1);
    assert_eq!(ui.path(), Page::Gallery.path());
    assert!(ui.app.tab().grid);
    // No sequences, no other files, newest first.
    assert_eq!(ui.rows(), ["deep.png", "frame_0005.png", "frame_0003.png", "frame_0002.png", "frame_0001.png"]);
    assert!(ui.shows("March 2024") && ui.shows("January 2024"));

    // Down goes to the same column of the next month, not eight items ahead.
    ui.key(Modifiers::NONE, Key::Home);
    ui.key(Modifiers::NONE, Key::ArrowRight);
    ui.key(Modifiers::NONE, Key::ArrowDown);
    assert_eq!(ui.selected().as_deref(), Some("frame_0002.png"));
    ui.key(Modifiers::NONE, Key::ArrowUp);
    assert_eq!(ui.selected().as_deref(), Some("frame_0005.png"));
    // Files keep their real place.
    let tab = ui.app.tab();
    assert_eq!(tab.folder.open_path(tab.order[0]), dir.0.join("alpha").join("inner").join("deep.png"));

    // A normal folder is a list by name again.
    ui.key(Modifiers::ALT, Key::ArrowLeft);
    assert!(!ui.app.tab().grid);
    assert_eq!(ui.rows()[..2], ["alpha", "beta"]);
}

impl Ui {
    /// Waits for file operations and for the folder to show their result.
    fn wait_for_jobs(&mut self) {
        self.wait_for(|app| app.jobs == 0);
        self.settle();
    }

    fn can(&self, command: Command) -> bool {
        self.app.ability().allows(command)
    }
}

#[test]
fn new_rename_delete_and_undo() {
    let dir = TempDir::new("files");
    let mut ui = Ui::new(&dir.0);
    assert!(ui.can(Command::NewFolder) && !ui.can(Command::Delete) && !ui.can(Command::Undo));
    ui.click("New", 1);
    ui.click("Folder", 1);
    ui.wait_for_jobs();
    // The new folder is there, and its name can be typed right away.
    assert!(dir.0.join("New folder").is_dir());
    assert_eq!(ui.selected().as_deref(), Some("New folder"));
    ui.type_text("my stuff");
    assert_eq!(ui.app.tab().params.filter, "", "typed into the name, not into the search");
    ui.key(Modifiers::NONE, Key::Enter);
    ui.wait_for_jobs();
    assert!(dir.0.join("my stuff").is_dir() && !dir.0.join("New folder").exists());
    assert_eq!(ui.selected().as_deref(), Some("my stuff"));
    ui.key(Modifiers::CTRL, Key::Z);
    ui.wait_for_jobs();
    assert!(dir.0.join("New folder").is_dir());
    ui.key(Modifiers::CTRL, Key::Z);
    ui.wait_for_jobs();
    assert_eq!(ui.rows().len(), 6);

    // F2 selects the name without its extension. Escape changes nothing.
    ui.click("red.txt", 1);
    ui.key(Modifiers::NONE, Key::F2);
    ui.type_text("x");
    ui.key(Modifiers::NONE, Key::Escape);
    assert!(ui.app.tab().rename.is_none() && dir.0.join("red.txt").exists());
    ui.key(Modifiers::NONE, Key::F2);
    ui.type_text("a?");
    ui.key(Modifiers::NONE, Key::Enter);
    assert!(ui.app.tab().rename.as_ref().unwrap().problem.is_some());
    ui.key(Modifiers::NONE, Key::Backspace);
    ui.key(Modifiers::NONE, Key::Enter);
    ui.wait_for_jobs();
    assert!(dir.0.join("a.txt").exists() && !dir.0.join("red.txt").exists());
    // An existing name is refused, and nothing is overwritten.
    ui.key(Modifiers::NONE, Key::F2);
    ui.type_text("blue");
    ui.key(Modifiers::NONE, Key::Enter);
    ui.wait_for_jobs();
    assert_eq!(std::fs::read_to_string(dir.0.join("blue.txt")).unwrap(), "blue.txt");
    assert!(dir.0.join("a.txt").exists());

    // Delete takes all frames of the sequence, and undo brings them back.
    ui.click("frame_0001-0005.png", 1);
    assert!(!ui.can(Command::Rename));
    ui.key(Modifiers::NONE, Key::Delete);
    ui.wait_for_jobs();
    assert!(!dir.0.join("frame_0001.png").exists() && !dir.0.join("frame_0005.png").exists());
    ui.key(Modifiers::CTRL, Key::Z);
    ui.wait_for_jobs();
    assert!(dir.0.join("frame_0001.png").exists() && dir.0.join("frame_0005.png").exists());
}

#[test]
fn permanent_delete_asks_first() {
    let dir = TempDir::new("forever");
    let mut ui = Ui::new(&dir.0);
    let file = dir.0.join("blue.txt");
    ui.click("blue.txt", 1);
    ui.app.act(Action::Do(Command::DeleteForever));
    ui.settle();
    assert!(ui.shows("Delete permanently?") && ui.shows("This is permanent. You can't undo it."));
    // No key gets through to the files, and Enter means Cancel.
    ui.key(Modifiers::NONE, Key::Delete);
    assert_eq!(ui.app.jobs, 0);
    ui.key(Modifiers::NONE, Key::Enter);
    assert!(ui.app.confirm.is_none() && file.exists());

    ui.app.act(Action::Do(Command::DeleteForever));
    ui.settle();
    ui.click("Cancel", 1);
    assert!(ui.app.confirm.is_none() && file.exists());
    ui.app.act(Action::Do(Command::DeleteForever));
    ui.settle();
    ui.click("Delete permanently", 1);
    ui.wait_for_jobs();
    assert!(!file.exists() && ui.app.undo.is_empty());
}

#[test]
fn delete_on_a_network_folder_asks_first() {
    let dir = TempDir::new("share");
    let text = dir.0.to_string_lossy().into_owned();
    let share = PathBuf::from(format!(r"\\localhost\{}$\{}", &text[..1], &text[3..]));
    let mut ui = Ui::new(&share);
    if ui.app.tab().error.is_some() {
        return; // This PC does not share its drives.
    }
    ui.click("red.txt", 1);
    ui.key(Modifiers::NONE, Key::Delete);
    ui.wait_for_jobs();
    assert!(ui.shows("This is on a network location, which has no Recycle Bin."));
    assert!(dir.0.join("red.txt").exists());
    ui.key(Modifiers::NONE, Key::Escape);
    assert!(ui.app.confirm.is_none() && dir.0.join("red.txt").exists());
}

#[test]
fn tabs_with_the_mouse() {
    let dir = TempDir::new("tabmouse");
    let mut ui = Ui::new(&dir.0);
    ui.app.act(Action::NewTab(dir.0.join("alpha")));
    ui.app.act(Action::NewTab(dir.0.join("beta")));
    ui.settle();
    let names = |ui: &Ui| ui.app.tabs.iter().map(|t| t.title()).collect::<Vec<_>>()[1..].to_vec();
    assert_eq!(names(&ui), ["alpha", "beta"]);
    let tab = |ui: &Ui, name: &str| ui.nodes.iter().find(|(l, r)| l == name && r.top() < 40.0).unwrap().1;

    // Drag beta to the front of alpha.
    let (from, to) = (tab(&ui, "beta").center(), tab(&ui, "alpha").center());
    let button = |pos, pressed| {
        let (button, modifiers) = (PointerButton::Primary, Modifiers::NONE);
        Event::PointerButton { pos, button, pressed, modifiers }
    };
    ui.frame(vec![Event::PointerMoved(from)]);
    ui.frame(vec![button(from, true)]);
    for step in 1..=10 {
        ui.frame(vec![Event::PointerMoved(from + (to - from) * (step as f32 / 10.0))]);
    }
    ui.frame(vec![button(to, false)]);
    ui.settle();
    assert_eq!(names(&ui), ["beta", "alpha"]);
    assert_eq!(ui.path(), dir.0.join("beta"));

    // The X shows up under the mouse. The middle button closes as well.
    let alpha = tab(&ui, "alpha");
    ui.frame(vec![Event::PointerMoved(alpha.center())]);
    ui.settle();
    ui.click("Close alpha", 1);
    assert_eq!(ui.app.tabs.len(), 2);
    let pos = tab(&ui, "beta").center();
    ui.frame(vec![Event::PointerMoved(pos)]);
    for pressed in [true, false] {
        let (button, modifiers) = (PointerButton::Middle, Modifiers::NONE);
        ui.frame(vec![Event::PointerButton { pos, button, pressed, modifiers }]);
    }
    ui.settle();
    assert_eq!(ui.app.tabs.len(), 1);
    ui.click("New tab", 1);
    assert_eq!(ui.app.tabs.len(), 2);
}

#[test]
fn narrow_windows_move_buttons_into_more() {
    let dir = TempDir::new("narrow");
    let mut ui = Ui::new(&dir.0);
    let all = ["New", "Cut", "Copy", "Paste", "Rename", "Share", "Delete", "Sort", "View", "Filter", "More"];
    let right = ["Sequences", "List", "Grid", "Details"];
    for width in [1280.0, 900.0, 640.0] {
        ui.width = width;
        ui.settle();
        let shown: Vec<Rect> = all
            .iter()
            .chain(&right)
            .filter_map(|name| ui.nodes.iter().find(|(l, r)| l == name && (95.0..102.0).contains(&r.top())))
            .map(|(_, rect)| *rect)
            .collect();
        // Nothing overlaps or sticks out.
        for (i, a) in shown.iter().enumerate() {
            assert!(a.left() >= 0.0 && a.right() <= width, "{a:?} at {width}");
            assert!(shown[i + 1..].iter().all(|b| !a.shrink(0.5).intersects(*b)), "overlap at {width}");
        }
        assert_eq!(shown.len() == all.len() + right.len(), width == 1280.0, "at {width}");
    }
    assert!(!ui.shows("Filter") && ui.shows("More"));
    ui.click("blue.txt", 1);
    ui.click("More", 1);
    ui.click("Sort", 1);
    ui.click("Descending", 1);
    assert!(ui.app.tab().params.descending);
}

#[test]
fn right_click_menus() {
    let dir = TempDir::new("menus");
    let mut ui = Ui::new(&dir.0);
    ui.click_right("blue.txt");
    assert!(ui.shows("Open with…") && ui.shows("Show more options") && ui.shows("Properties"));
    // Only folders can be pinned.
    assert!(!ui.shows("Pin to Quick access"));
    ui.key(Modifiers::NONE, Key::Escape);
    ui.click_right("alpha");
    assert!(ui.shows("Pin to Quick access"));
    ui.click("Open in new tab", 1);
    assert_eq!((ui.app.tabs.len(), ui.path()), (2, dir.0.join("alpha")));

    // The menu of the folder itself, below the last row.
    let pos = pos2(600.0, 600.0);
    ui.frame(vec![Event::PointerMoved(pos)]);
    for pressed in [true, false] {
        let (button, modifiers) = (PointerButton::Secondary, Modifiers::NONE);
        ui.frame(vec![Event::PointerButton { pos, button, pressed, modifiers }]);
    }
    ui.settle();
    ui.click("New text document", 1);
    ui.wait_for_jobs();
    assert!(dir.0.join("alpha").join("New Text Document.txt").exists());
}

#[test]
fn filter_by_kind() {
    let dir = TempDir::new("kinds");
    let mut ui = Ui::new(&dir.0);
    ui.click("Filter", 1);
    ui.click("Images", 1);
    assert_eq!(ui.rows(), ["frame_0001-0005.png"]);
    // The menu is still open, for a second thought.
    ui.click("Folders", 1);
    assert_eq!(ui.rows(), ["alpha", "beta"]);
    ui.click("Everything", 1);
    assert_eq!(ui.rows().len(), 6);
}

impl Ui {
    fn groups(&mut self) -> Vec<(String, usize)> {
        self.app.tab().groups.iter().map(|g| (g.title.clone(), g.count)).collect()
    }
}

/// Files and folders with these ages in days.
fn set_ages(dir: &Path, ages: &[(&str, u64)]) {
    use std::os::windows::fs::OpenOptionsExt;
    const WRITE_ATTRIBUTES: u32 = 0x100;
    const BACKUP_SEMANTICS: u32 = 0x0200_0000; // Needed for folders.
    for (name, days) in ages {
        let mut options = std::fs::File::options();
        let file = options.access_mode(WRITE_ATTRIBUTES).custom_flags(BACKUP_SEMANTICS).open(dir.join(name)).unwrap();
        file.set_modified(std::time::SystemTime::now() - Duration::from_secs(days * 86_400)).unwrap();
    }
}

#[test]
fn groups_by_date() {
    let dir = TempDir::new("dates");
    set_ages(&dir.0, &[("alpha", 1000), ("beta", 0), ("red.txt", 1), ("blue.txt", 1), ("readme.txt", 1000)]);
    let mut ui = Ui::new(&dir.0);
    assert!(ui.groups().is_empty());

    // Turn it on in the Sort menu.
    ui.click("Sort", 1);
    ui.click("Date modified", 1);
    ui.key(Modifiers::NONE, Key::Escape);
    let expected = [("Today", 2), ("Yesterday", 2), ("A long time ago", 2)].map(|(t, n)| (t.to_owned(), n));
    assert_eq!(ui.groups(), expected);
    let all = ["beta", "frame_0001-0005.png", "blue.txt", "red.txt", "alpha", "readme.txt"];
    assert_eq!(ui.rows(), all);

    for grid in [false, true] {
        ui.click(if grid { "Grid" } else { "List" }, 1);
        assert_eq!(ui.app.tab().grid, grid);
        assert!(ui.shows("Today") && ui.shows("Yesterday") && ui.shows("A long time ago"));

        // A click on the heading closes the group. Nothing inside stays selected.
        ui.click("red.txt", 1);
        ui.click("Yesterday", 1);
        assert_eq!(ui.rows(), ["beta", "frame_0001-0005.png", "alpha", "readme.txt"]);
        assert!(ui.shows("Yesterday") && !ui.shows("red.txt"));
        assert!(ui.all_selected().is_empty());
        assert!(ui.shows("6 items"));
        // The arrow keys jump over it.
        ui.click("frame_0001-0005.png", 1);
        ui.key(Modifiers::NONE, Key::ArrowDown);
        ui.key(Modifiers::NONE, Key::ArrowUp);
        assert!(ui.rows()[..2].contains(&ui.selected().unwrap()));
        ui.click("Yesterday", 1);
        assert_eq!(ui.rows(), all);
    }

    // With every group closed the headings are still there.
    for title in ["Today", "Yesterday", "A long time ago"] {
        ui.click(title, 1);
    }
    assert!(ui.rows().is_empty());
    ui.key(Modifiers::NONE, Key::ArrowDown);
    ui.key(Modifiers::CTRL, Key::A);
    assert!(ui.all_selected().is_empty());
    ui.click("A long time ago", 1);
    assert_eq!(ui.rows(), ["alpha", "readme.txt"]);

    // Other folders and later runs have groups as well.
    ui.time += 1.0; // Or it would count as a triple click.
    ui.click("alpha", 2);
    assert_eq!(ui.path(), dir.0.join("alpha"));
    assert_eq!(ui.groups().len(), 1);
    drop(ui);
    let mut ui = Ui::new(&dir.0);
    assert_eq!(ui.groups(), expected);
    assert!(ui.app.tab().grid);
    ui.click("List", 1);
    // Oldest first turns the groups around.
    ui.click("Modified", 1);
    assert_eq!(ui.groups()[0].0, "A long time ago");
    ui.click("Modified", 1);
    assert_eq!(ui.groups()[0].0, "Today");
}

#[test]
fn downloads_start_grouped() {
    let dir = TempDir::new("downloads");
    set_ages(&dir.0, &[("red.txt", 1)]);
    let mut ui = Ui::new(&dir.0);
    ui.app.set_downloads(&dir.0.join("alpha"));
    set_ages(&dir.0.join("alpha"), &[("inner", 1000)]);
    ui.click("alpha", 2);
    assert_eq!(ui.rows(), ["deep.txt", "inner"]);
    assert_eq!(ui.groups().len(), 2);
    ui.click("Sort", 1);
    ui.click("No groups", 1);
    ui.key(Modifiers::NONE, Key::Escape);
    assert!(ui.groups().is_empty());
    // Closing finishes saving.
    drop(ui);
    let data = Store::open(Some(settings_file(&dir.0))).data.clone();
    assert_eq!((data.downloads.group, data.folders.group), (GroupBy::None, GroupBy::None));

    // Folders elsewhere stay as they were.
    let mut ui = Ui::new(&dir.0);
    assert_eq!(ui.rows()[..2], ["alpha", "beta"]);
    assert!(ui.groups().is_empty());
}

#[test]
fn the_last_session_comes_back() {
    let dir = TempDir::new("session");
    let start = |dir: &Path| {
        Ui::with(Options {
            paths: Vec::new(),
            settings_file: Some(settings_file(dir)),
            live_places: false,
            window: 0,
            restore: true,
            at: None,
            read_only: false,
        })
    };
    let mut ui = start(&dir.0);
    ui.app.act(Action::Navigate(dir.0.clone()));
    ui.settle();
    ui.click("Size", 1);
    ui.click("Grid", 1);
    ui.app.act(Action::NewTab(dir.0.join("alpha")));
    ui.settle();
    // New tabs look like the last choice.
    assert!(ui.app.tab().grid && ui.app.tab().params.sort == SortBy::Size);
    ui.app.act(Action::NewTab(PathBuf::from(r"\\wsl.localhost\none")));
    ui.app.act(Action::SelectTab(1));
    ui.settle();
    drop(ui);

    let mut ui = start(&dir.0);
    assert_eq!((ui.app.tabs.len(), ui.app.active), (3, 1));
    assert_eq!(ui.rows(), ["inner", "deep.txt"]);
    assert!(ui.app.tab().grid && ui.app.tab().params.sort == SortBy::Size);
    // The others wait until they are looked at.
    assert!(ui.app.tabs[0].asleep && ui.app.tabs[2].asleep);
    ui.app.act(Action::SelectTab(0));
    ui.settle();
    assert_eq!(ui.rows().len(), 6);
    ui.app.act(Action::CloseTab(1));
    // Linux never starts by itself, also not when it was in front.
    ui.app.active = 1;
    ui.settle();
    drop(ui);
    let mut ui = start(&dir.0);
    assert!(ui.app.active == 1 && ui.app.tab().asleep && ui.shows("Linux is not started yet"));
    drop(ui);

    // Opened for one folder: that is all it shows, and the session stays.
    let mut ui = Ui::new(&dir.0.join("beta"));
    assert_eq!((ui.app.tabs.len(), ui.path()), (1, dir.0.join("beta")));
    drop(ui);
    assert_eq!(start(&dir.0).app.tabs.len(), 2);
}

#[test]
fn search_in_subfolders() {
    let dir = TempDir::new("deep");
    std::fs::write(dir.0.join("alpha").join("inner").join("red wine.txt"), "x").unwrap();
    std::fs::create_dir(dir.0.join(".cache")).unwrap();
    std::fs::write(dir.0.join(".cache").join("red.txt"), "x").unwrap();
    let mut ui = Ui::new(&dir.0);
    assert!(!ui.rows().contains(&".cache".into()));
    assert!(!ui.shows("Search subfolders"));
    ui.type_text("red");
    assert_eq!(ui.rows(), ["red.txt"]);
    ui.click("Search subfolders", 1);
    assert_eq!(ui.rows(), ["red wine.txt", "red.txt"]);
    assert!(ui.shows("2 found in 4 folders"), "{:?}", ui.nodes);
    assert!(!ui.can(Command::NewFolder) && ui.can(Command::SelectAll));

    // More letters search again.
    ui.click_at(ui.nodes.iter().find(|(l, _)| l == "Clear search").unwrap().1.center() - vec2(40.0, 0.0), 1);
    ui.type_text(" wi");
    assert_eq!(ui.rows(), ["red wine.txt"]);
    // Hidden folders are searched once they are shown.
    ui.click("View", 1);
    ui.click("Hidden files", 1);
    ui.key(Modifiers::NONE, Key::Escape);
    assert!(ui.rows().is_empty() || ui.rows() == ["red wine.txt"]);

    // Its folder opens with the file selected.
    ui.app.act(Action::Navigate(dir.0.join("alpha")));
    ui.settle();
    ui.type_text("wine");
    ui.key(Modifiers::NONE, Key::Enter);
    assert_eq!(ui.rows(), ["red wine.txt"]);
    ui.click_right("red wine.txt");
    ui.click("Open file location", 1);
    assert_eq!(ui.path(), dir.0.join("alpha").join("inner"));
    assert_eq!(ui.selected().as_deref(), Some("red wine.txt"));

    // Escape goes back to the folder itself.
    ui.app.act(Action::Navigate(dir.0.clone()));
    ui.settle();
    ui.type_text("deep");
    ui.key(Modifiers::NONE, Key::Enter);
    assert_eq!(ui.rows(), ["deep.txt"]);
    // A file that is deleted leaves the results.
    ui.click("deep.txt", 1);
    ui.key(Modifiers::NONE, Key::Delete);
    ui.wait_for_jobs();
    assert!(ui.rows().is_empty());
    ui.key(Modifiers::CTRL, Key::Z);
    ui.wait_for_jobs();
    assert_eq!(ui.rows(), ["deep.txt"]);
    ui.key(Modifiers::NONE, Key::Escape);
    assert!(ui.app.tab().search.is_none() && ui.rows().contains(&".cache".into()));
}

#[test]
fn home_page() {
    let dir = TempDir::new("home");
    let file = |name: &str, opened, favorite| crate::home::Recent { path: dir.0.join(name), opened, favorite };
    let now = 134_000_000_000_000_000;
    *crate::home::TEST_FILES.lock().unwrap() = vec![
        file("red.txt", now - 5, false),
        file(r"alpha\deep.txt", now, false),
        file("blue.txt", 0, true),
        file("gone.txt", now, false),
    ];
    let mut ui = Ui::new(&dir.0);
    ui.places(Source::WindowsPins, &[("My pin", &dir.0.join("beta"), Kind::Folder)]);
    // The names would be on screen twice.
    ui.app.settings.data.details = false;
    ui.key(Modifiers::CTRL, Key::T);
    assert_eq!(ui.path(), Page::Home.path());
    let groups = |ui: &mut Ui| ui.groups().into_iter().map(|(t, n)| format!("{t} {n}")).collect::<Vec<_>>();
    assert_eq!(groups(&mut ui), ["Favorites 1", "Recent 2"]);
    // The last opened first, and nothing that is gone.
    assert_eq!(ui.rows(), ["blue.txt", "deep.txt", "red.txt"]);
    assert!(ui.shows("Favorites") && !ui.can(Command::NewFolder) && ui.can(Command::SelectAll));

    ui.click_right("deep.txt");
    ui.click("Add to Favorites", 1);
    ui.wait_for(|app| app.tab().groups[0].count == 2);
    ui.settle();
    ui.click_right("deep.txt");
    ui.click("Open file location", 1);
    assert_eq!((ui.path(), ui.selected().as_deref()), (dir.0.join("alpha"), Some("deep.txt")));
    ui.key(Modifiers::ALT, Key::ArrowLeft);
    assert_eq!(groups(&mut ui), ["Favorites 2", "Recent 1"]);

    // The cards on top open like in the sidebar.
    for grid in ["Grid", "List"] {
        ui.click(grid, 1);
        ui.click("My pin", 1);
        assert_eq!(ui.path(), dir.0.join("beta"));
        ui.key(Modifiers::ALT, Key::ArrowLeft);
    }
    ui.type_text("zzz");
    assert!(ui.rows().is_empty() && !ui.app.tab().can_search());
    drop(ui);
    assert_eq!(Store::open(Some(settings_file(&dir.0))).data.favorites, [dir.0.join(r"alpha\deep.txt")]);
}

#[test]
fn drag_and_drop() {
    let dir = TempDir::new("drag");
    let mut ui = Ui::new(&dir.0);
    ui.app.settings.data.details = false;
    ui.settle();
    let at = |ui: &Ui, label: &str| ui.nodes.iter().find(|(l, _)| l == label).unwrap().1.center();
    let mouse = |ui: &mut Ui, pos: Pos2, pressed: Option<bool>| {
        ui.frame(vec![Event::PointerMoved(pos)]);
        if let Some(pressed) = pressed {
            let (button, modifiers) = (PointerButton::Primary, Modifiers::NONE);
            ui.frame(vec![Event::PointerButton { pos, button, pressed, modifiers }]);
        }
    };

    // A click with a shaky hand drags nothing.
    let red = at(&ui, "red.txt");
    mouse(&mut ui, red, Some(true));
    mouse(&mut ui, red + vec2(2.0, 2.0), None);
    assert_eq!(drag::dragged_files(&ui.ctx), None);
    mouse(&mut ui, red + vec2(30.0, 5.0), None);
    assert_eq!(drag::dragged_files(&ui.ctx), Some(vec![dir.0.join("red.txt")]));
    assert_eq!(ui.selected().as_deref(), Some("red.txt"));

    mouse(&mut ui, red, Some(false));
    drag::end_for_test(&ui.ctx);

    // On a busy PC, everything from pressing to moving on can come in one frame.
    let blue = at(&ui, "blue.txt");
    ui.key(Modifiers::NONE, Key::Escape);
    ui.click("readme.txt", 1);
    let button = |pressed, pos| {
        Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE }
    };
    ui.frame(vec![Event::PointerMoved(red), button(true, red), Event::PointerMoved(blue), Event::PointerMoved(blue)]);
    for _ in 0..3 {
        ui.frame(vec![]);
    }
    assert_eq!(ui.selected().as_deref(), Some("red.txt"));
    assert_eq!(drag::dragged_files(&ui.ctx), Some(vec![dir.0.join("red.txt")]));
    ui.frame(vec![button(false, blue)]);
    ui.settle();
    ui.frame(vec![Event::PointerMoved(blue), button(true, blue), button(false, blue), Event::PointerMoved(red)]);
    ui.settle();
    assert_eq!(ui.selected().as_deref(), Some("blue.txt"));
    ui.click("red.txt", 1);

    // Over a folder, with Ctrl, over a file, and over the title bar.
    let files = [dir.0.join("red.txt")];
    let alpha = at(&ui, "alpha");
    let target = drag::pretend(&ui.ctx, &files, alpha, false).unwrap();
    assert_eq!((target.to, target.copy), (dir.0.join("alpha"), false));
    ui.frame(vec![]);
    ui.frame(vec![]);
    assert!(ui.shows("Move to alpha"));
    assert!(drag::pretend(&ui.ctx, &files, alpha, true).unwrap().copy);
    assert_eq!(drag::pretend(&ui.ctx, &files, at(&ui, "blue.txt"), false), None);
    assert_eq!(drag::pretend(&ui.ctx, &files, pos2(600.0, 20.0), false), None);
    // From another folder, a file is as good as the empty space around it.
    let other = [dir.0.join("alpha").join("deep.txt")];
    assert_eq!(drag::pretend(&ui.ctx, &other, at(&ui, "blue.txt"), false).unwrap().to, dir.0);

    let (done, finished) = crossbeam_channel::bounded(0);
    let (files, to) = (files.to_vec(), dir.0.join("alpha"));
    ui.send(vec![Msg::Dropped(drag::Dropped { files, to, copy: false, done })]);
    ui.wait_for_jobs();
    assert_eq!(finished.try_recv(), Err(crossbeam_channel::TryRecvError::Disconnected));
    assert!(dir.0.join("alpha").join("red.txt").exists() && !ui.rows().contains(&"red.txt".into()));
    ui.key(Modifiers::CTRL, Key::Z);
    ui.wait_for_jobs();
    assert!(ui.rows().contains(&"red.txt".into()));

    // Held over another tab for a moment, that tab opens.
    ui.app.act(Action::NewTab(dir.0.join("beta")));
    ui.settle();
    assert_eq!(ui.path(), dir.0.join("beta"));
    let first = pos2(100.0, 25.0);
    assert_eq!(drag::pretend(&ui.ctx, &other, first, false).unwrap().to, dir.0);
    ui.wait_for(|app| app.active == 0);
    ui.settle();
    // Nothing takes files while a question is open.
    ui.click("red.txt", 1);
    ui.key(Modifiers::SHIFT, Key::Delete);
    ui.app.act(Action::Do(Command::DeleteForever));
    ui.frame(vec![]);
    ui.frame(vec![]);
    assert_eq!(drag::pretend(&ui.ctx, &other, alpha, false), None);
}

#[test]
fn icons_of_programs() {
    let dir = TempDir::new("app-icons");
    std::fs::copy(dir.0.join("frame_0001.png"), dir.0.join("beta").join("photo.png")).unwrap();
    std::fs::write(dir.0.join("scene.blend1"), "?").unwrap();
    std::fs::write(dir.0.join("pack.zip"), "?").unwrap();
    let mut ui = Ui::new(&dir.0);
    let is_type = |key: &Load, ext: &str| matches!(key, Load::Icon(IconOf::Type(e), _) if e == ext);
    ui.wait_for(|app| app.thumbs.has(|key| is_type(key, "txt")));
    assert!(!ui.app.thumbs.has(|key| is_type(key, "zip")));
    assert!(!ui.app.thumbs.has(|key| matches!(key, Load::Inside(..))));
    // Only the folder with a photo gets one, and only in the grid.
    ui.click("Grid", 1);
    ui.wait_for(|app| app.thumbs.has(|key| matches!(key, Load::Inside(folder, _) if folder.ends_with("beta"))));
    assert!(!ui.app.thumbs.has(|key| matches!(key, Load::Inside(folder, _) if folder.ends_with("alpha"))));

    ui.click("View", 1);
    ui.click("FastFiles icons", 1);
    ui.key(Modifiers::NONE, Key::Escape);
    assert!(!ui.app.thumbs.app_icons);
    drop(ui);
    let ui = Ui::new(&dir.0);
    assert!(!ui.app.thumbs.app_icons);
    assert!(!ui.app.thumbs.has(|key| matches!(key, Load::Icon(..))));
}

impl Ui {
    /// Frame on screen in the preview, frame in the texture, and the text.
    fn previewed(&self) -> (usize, Option<usize>, Option<String>) {
        let (at, drawn, text) = self.app.preview.as_ref().expect("no preview").state();
        (at, drawn, text.map(String::from))
    }

    fn has(&self, text: &str) -> bool {
        self.nodes.iter().any(|(label, _)| label == text)
    }
}

#[test]
fn preview_with_space() {
    let dir = TempDir::new("preview");
    let mut ui = Ui::new(&dir.0);
    ui.click("blue.txt", 1);
    ui.key(Modifiers::NONE, Key::Space);
    ui.wait_for(|app| app.preview.as_ref().unwrap().state().2.is_some());
    assert_eq!(ui.previewed().2.as_deref(), Some("blue.txt"));
    // Nothing of the window behind can be used.
    assert!(!ui.has("Address bar") && !ui.has("Play"));
    ui.type_text("x");
    assert_eq!(ui.app.tab().params.filter, "");

    // The arrow keys go on to the sequence, which plays. It is not made of photos.
    ui.key(Modifiers::NONE, Key::ArrowRight);
    assert_eq!(ui.selected().as_deref(), Some("frame_0001-0005.png"));
    assert!(ui.app.preview.as_ref().unwrap().playing);
    ui.wait_for(|app| app.preview.as_ref().unwrap().state().0 == 2);
    ui.click("Pause", 1);
    assert!(!ui.app.preview.as_ref().unwrap().playing);
    // Every frame can be looked at. The fourth is missing and keeps the third.
    let at = ui.previewed().0 as isize;
    assert!(ui.app.preview.as_mut().unwrap().step(-at));
    for (at, drawn) in [(0, 0), (1, 1), (2, 2), (3, 2), (4, 4)] {
        ui.wait_for(|app| app.preview.as_ref().unwrap().state().1 == Some(drawn));
        assert_eq!(ui.previewed().0, at);
        if at < 4 {
            ui.type_text(".");
        }
    }
    // After the last frame comes the next file, and back again.
    ui.type_text(">");
    assert_eq!(ui.selected().as_deref(), Some("readme.txt"));
    ui.click("Previous", 1);
    assert_eq!(ui.selected().as_deref(), Some("frame_0001-0005.png"));
    ui.click("Pause", 1);
    let bar = ui.nodes.iter().find(|(label, _)| label == "Timeline").unwrap().1;
    ui.click_at(bar.right_center() - vec2(10.0, 0.0), 1);
    assert_eq!(ui.previewed().0, 4);
    ui.click("24 fps", 1);
    assert_eq!(ui.app.settings.data.fps, 25);

    ui.key(Modifiers::NONE, Key::Escape);
    assert!(ui.app.preview.is_none() && ui.has("Address bar"));
    ui.key(Modifiers::NONE, Key::Space);
    ui.key(Modifiers::NONE, Key::Space);
    assert!(ui.app.preview.is_none());
    // In the search box, Space is a letter.
    ui.type_text("red");
    ui.key(Modifiers::NONE, Key::Space);
    assert!(ui.app.preview.is_none());
}

#[test]
fn preview_goes_through_photos() {
    let dir = TempDir::new("photos");
    for n in [1234u32, 1235, 1237] {
        let color = image::Rgb([(n - 1200) as u8 * 5, 80, 60]);
        image::RgbImage::from_pixel(60, 40, color).save(dir.0.join(format!("IMG_{n}.jpg"))).unwrap();
    }
    let mut ui = Ui::new(&dir.0);
    ui.click("IMG_1234-1237.jpg", 1);
    ui.key(Modifiers::NONE, Key::Space);
    let name = |ui: &Ui| {
        let photo = ui.app.preview.as_ref().unwrap().photo();
        photo.map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
    };
    // Photos do not play on their own, and the one in between is not missed.
    assert!(!ui.app.preview.as_ref().unwrap().playing);
    for (at, shown) in ["IMG_1234.jpg", "IMG_1235.jpg", "IMG_1237.jpg"].into_iter().enumerate() {
        ui.wait_for(|app| app.preview.as_ref().unwrap().state().1 == Some(at));
        assert_eq!(name(&ui).as_deref(), Some(shown));
        match at {
            0 => ui.click("Next", 1),
            1 => ui.type_text(">"),
            _ => ui.key(Modifiers::NONE, Key::ArrowRight),
        }
    }
    assert_eq!(ui.selected().as_deref(), Some("readme.txt"));
    // Backwards it starts with the last photo.
    ui.type_text("<");
    assert_eq!(name(&ui).as_deref(), Some("IMG_1237.jpg"));
    ui.click("Previous", 1);
    assert_eq!(name(&ui).as_deref(), Some("IMG_1235.jpg"));
    ui.key(Modifiers::NONE, Key::ArrowLeft);
    ui.key(Modifiers::NONE, Key::ArrowLeft);
    assert_eq!(ui.selected().as_deref(), Some("frame_0001-0005.png"));
    // At both ends there is nothing more.
    ui.key(Modifiers::NONE, Key::Home);
    assert!(ui.has("Next") && !ui.has("Previous"));
    ui.key(Modifiers::NONE, Key::End);
    assert!(!ui.has("Next") && ui.has("Previous"));

    // Photos with normal names.
    ui.key(Modifiers::NONE, Key::Escape);
    ui.click("Sequences", 1);
    ui.click("IMG_1234.jpg", 1);
    ui.key(Modifiers::NONE, Key::Space);
    ui.type_text(">");
    assert_eq!(ui.selected().as_deref(), Some("IMG_1235.jpg"));
    ui.click("Previous", 1);
    assert_eq!(ui.selected().as_deref(), Some("IMG_1234.jpg"));
}

fn photo_folder(name: &str) -> TempDir {
    let dir = TempDir::new(name);
    image::RgbImage::from_pixel(6000, 3000, image::Rgb([90, 60, 200])).save(dir.0.join("large.png")).unwrap();
    image::RgbImage::from_pixel(100, 60, image::Rgb([20, 60, 200])).save(dir.0.join("little.png")).unwrap();
    dir
}

#[test]
fn photos_open_in_the_viewer() {
    let dir = photo_folder("viewer");
    let mut ui = Ui::new(&dir.0);
    let view = |ui: &Ui| ui.app.preview.as_ref().unwrap().view();
    let drawn = |app: &mut FastFiles| app.preview.as_ref().unwrap().state().1 == Some(0);
    ui.click("large.png", 2);
    ui.wait_for(drawn);
    ui.frame(vec![]);
    assert!(ui.has("Rotate") && ui.has("Zoom in"));
    let (zoom, _, _, pieces) = view(&ui);
    assert_eq!((zoom, pieces), (1.0, 0));

    // The wheel zooms in on what is under the mouse, which loads all pixels.
    let mouse = pos2(900.0, 300.0);
    for _ in 0..8 {
        let delta = vec2(0.0, 60.0);
        let (unit, modifiers, phase) = (egui::MouseWheelUnit::Point, Modifiers::NONE, egui::TouchPhase::Move);
        ui.frame(vec![Event::PointerMoved(mouse), Event::MouseWheel { unit, delta, modifiers, phase, source: egui::MouseWheelSource::Unknown }]);
    }
    for _ in 0..30 {
        ui.frame(vec![]);
    }
    let (zoom, offset, ..) = view(&ui);
    assert!(zoom > 2.0, "{zoom}");
    assert!(offset.x < -100.0 && offset.y > 10.0, "{offset:?}");
    // 6000 x 3000 in pieces of 2048.
    ui.wait_for(|app| app.preview.as_ref().unwrap().view().3 == 6);

    // Moving it, but not beyond its edge.
    let button = |pos, pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
    let drag = |ui: &mut Ui, by: egui::Vec2| {
        ui.frame(vec![Event::PointerMoved(mouse)]);
        ui.frame(vec![button(mouse, true)]);
        for step in 1..=4 {
            ui.frame(vec![Event::PointerMoved(mouse + by * step as f32 / 4.0)]);
        }
        ui.frame(vec![button(mouse + by, false)]);
        ui.frame(vec![]);
    };
    drag(&mut ui, vec2(-60.0, 0.0));
    let moved = view(&ui).1;
    assert!(moved.x < offset.x - 40.0, "{offset:?} {moved:?}");
    for _ in 0..12 {
        drag(&mut ui, vec2(-800.0, 0.0));
    }
    let edge = view(&ui).1;
    drag(&mut ui, vec2(-800.0, 0.0));
    assert_eq!(view(&ui).1, edge);

    ui.type_text("r");
    assert_eq!((view(&ui).0, view(&ui).2), (1.0, 1));
    ui.type_text("1");
    assert!(view(&ui).0 > 4.0);
    ui.type_text("0");
    assert_eq!(view(&ui).0, 1.0);
    ui.click("Zoom in", 1);
    ui.click("Zoom in", 1);
    ui.click("Zoom out", 1);
    assert!((view(&ui).0 - 1.25).abs() < 0.01);

    // The next one starts as a whole. It is small, and has no more pixels to load.
    ui.type_text(">");
    assert_eq!(ui.selected().as_deref(), Some("little.png"));
    ui.wait_for(drawn);
    ui.frame(vec![]);
    assert_eq!((view(&ui).0, view(&ui).2), (1.0, 0));
    ui.type_text("+");
    ui.frame(vec![]);
    assert!(view(&ui).0 > 1.2 && view(&ui).3 == 0);

    // Enter is for the other program, and does not come back here.
    ui.key(Modifiers::NONE, Key::Enter);
    assert!(ui.app.preview.is_none());
    // A sequence opens here as well, but no text.
    ui.click("frame_0001-0005.png", 2);
    assert!(ui.app.preview.as_ref().unwrap().playing);
    ui.key(Modifiers::NONE, Key::Escape);
    ui.click("red.txt", 2);
    assert!(ui.app.preview.is_none());
    ui.app.settings.data.open_photos = false;
    ui.click("little.png", 2);
    assert!(ui.app.preview.is_none());
}

#[test]
fn copy_in_the_viewer() {
    let dir = photo_folder("viewer-copy");
    for n in 1..=4 {
        image::RgbImage::from_pixel(30, 20, image::Rgb([200, 60, n])).save(dir.0.join(format!("IMG_{n:04}.jpg"))).unwrap();
    }
    let mut ui = Ui::new(&dir.0);
    ui.click("IMG_0001-0004.jpg", 2);
    ui.wait_for(|app| app.preview.as_ref().unwrap().state().1 == Some(0));
    ui.type_text(">");
    ui.wait_for(|app| app.preview.as_ref().unwrap().state().1 == Some(1));
    // Only the photo on the screen, not all four.
    ui.frame(vec![Event::Copy]);
    assert_eq!(ui.app.copied, [dir.0.join("IMG_0002.jpg")]);

    let right_click = |ui: &mut Ui| {
        let pos = pos2(640.0, 380.0);
        ui.frame(vec![Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            let (button, modifiers) = (PointerButton::Secondary, Modifiers::NONE);
            ui.frame(vec![Event::PointerButton { pos, button, pressed, modifiers }]);
        }
        ui.settle();
    };
    ui.type_text(">");
    right_click(&mut ui);
    assert!(ui.has("Copy path") && ui.has("Properties"));
    // Esc closes only the menu.
    ui.key(Modifiers::NONE, Key::Escape);
    assert!(!ui.has("Copy path") && ui.app.preview.is_some());
    right_click(&mut ui);
    let copy = ui.nodes.iter().filter(|(label, _)| label == "Copy").min_by(|a, b| a.1.top().total_cmp(&b.1.top())).unwrap().1;
    ui.click_at(copy.center(), 1);
    assert_eq!(ui.app.copied, [dir.0.join("IMG_0003.jpg")]);
    assert!(!ui.has("Copy path") && ui.app.preview.is_some());
    // The button at the bottom.
    ui.type_text(">");
    ui.click("Copy", 1);
    assert_eq!(ui.app.copied, [dir.0.join("IMG_0004.jpg")]);

    // Pictures without a preview can be copied as well, but in a text Ctrl+C is for
    // the words.
    ui.key(Modifiers::NONE, Key::Escape);
    ui.click("red.txt", 1);
    ui.key(Modifiers::NONE, Key::Space);
    ui.wait_for(|app| app.preview.as_ref().unwrap().is_text());
    ui.frame(vec![Event::Copy]);
    assert_eq!(ui.app.copied, [dir.0.join("IMG_0004.jpg")]);
    ui.click("Copy", 1);
    assert_eq!(ui.app.copied, [dir.0.join("red.txt")]);
}

#[test]
fn starts_with_a_photo() {
    let dir = photo_folder("start");
    for n in 1..=4 {
        image::RgbImage::from_pixel(30, 20, image::Rgb([200, 60, n])).save(dir.0.join(format!("IMG_{n:04}.jpg"))).unwrap();
    }
    let start = |file: &str| {
        Ui::with(Options {
            paths: vec![dir.0.join(file)],
            settings_file: Some(settings_file(&dir.0)),
            live_places: false,
            window: 0,
            restore: true,
            at: None,
            read_only: false,
        })
    };
    let mut ui = start("little.png");
    assert_eq!((ui.path(), ui.selected().as_deref()), (dir.0.clone(), Some("little.png")));
    assert!(ui.app.preview.is_some());
    // One of several numbered photos.
    let ui = start("IMG_0003.JPG");
    let photo = ui.app.preview.as_ref().unwrap().photo().unwrap().to_path_buf();
    assert_eq!(photo, dir.0.join("IMG_0003.jpg"));
    // Deleted in the meantime.
    let mut ui = start("gone.png");
    assert!(ui.app.preview.is_none());
    assert_eq!(ui.path(), dir.0);
}

#[test]
fn preview_enter_opens() {
    let dir = TempDir::new("preview-open");
    let mut ui = Ui::new(&dir.0);
    // Without a selection it starts with the first item.
    ui.key(Modifiers::NONE, Key::Space);
    assert_eq!(ui.selected().as_deref(), Some("alpha"));
    ui.key(Modifiers::NONE, Key::Enter);
    assert!(ui.app.preview.is_none());
    assert_eq!(ui.path(), dir.0.join("alpha"));
    // An empty folder has nothing to show.
    ui.key(Modifiers::NONE, Key::ArrowDown);
    ui.key(Modifiers::NONE, Key::Enter);
    assert_eq!(ui.path(), dir.0.join("alpha").join("inner"));
    ui.key(Modifiers::NONE, Key::Space);
    assert!(ui.app.preview.is_none());
}

#[test]
fn preview_of_damaged_and_changed_files() {
    let dir = TempDir::new("preview-bad");
    std::fs::write(dir.0.join("bad.png"), b"\x89PNG\r\n\x1a\nnot really").unwrap();
    let mut ui = Ui::new(&dir.0);
    ui.click("bad.png", 1);
    ui.key(Modifiers::NONE, Key::Space);
    for _ in 0..100 {
        ui.frame(vec![]);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(ui.previewed(), (0, None, None));
    // It is loaded again once it was saved properly.
    image::RgbImage::from_pixel(30, 20, image::Rgb([200, 90, 20])).save(dir.0.join("bad.png")).unwrap();
    ui.key(Modifiers::NONE, Key::Escape);
    ui.key(Modifiers::NONE, Key::F5);
    ui.key(Modifiers::NONE, Key::Space);
    ui.wait_for(|app| app.preview.as_ref().unwrap().state().1 == Some(0));
    // The file is deleted while it is shown.
    std::fs::remove_file(dir.0.join("bad.png")).unwrap();
    ui.app.env.send(Msg::Changed(dir.0.clone()));
    ui.settle();
    ui.frame(vec![]);
}

#[test]
fn black_background_and_new_window() {
    let dir = TempDir::new("black");
    let mut ui = Ui::new(&dir.0);
    ui.click("View", 1);
    ui.click("Black background (OLED)", 1);
    assert!(ui.app.settings.data.black);
    ui.key(Modifiers::NONE, Key::Escape);
    // Tests do not start programs.
    ui.key(Modifiers::CTRL, Key::N);
    ui.key(Modifiers::CTRL | Modifiers::SHIFT, Key::N);
    assert_eq!(ui.app.new_windows, std::slice::from_ref(&dir.0));
}

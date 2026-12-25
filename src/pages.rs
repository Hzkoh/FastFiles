//! The "Home", "This PC" and "Network" pages.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use eframe::egui::{
    self, Align, Align2, FontId, Id, Layout, Rect, Response, RichText, ScrollArea, Sense, Stroke,
    StrokeKind, Ui, pos2, vec2,
};

use crate::app::Action;
use crate::glyphs::Glyph;
use crate::icons::{self, Icon};
use crate::network::{Device, Group, Network};
use crate::places::Kind;
use crate::sidebar::{Drive, Sidebar};
use crate::views::{self, format_count};
use crate::{drag, menu, theme, winfs};

/// A tab can show one of these instead of a folder. Their paths start with
/// `::`, which no real folder can.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    ThisPc,
    Network,
    /// Photos and videos. Drawn like a folder, unlike the two above.
    Gallery,
    /// Quick access, and below it favorites and recent files, like in a folder.
    Home,
}

impl Page {
    const ALL: [Self; 4] = [Self::ThisPc, Self::Network, Self::Gallery, Self::Home];

    /// Pages that show cards instead of files.
    pub fn of_cards(path: &Path) -> Option<Self> {
        Self::of(path).filter(|page| matches!(page, Self::ThisPc | Self::Network))
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::ThisPc => "This PC",
            Self::Network => "Network",
            Self::Gallery => "Gallery",
            Self::Home => "Home",
        }
    }

    pub fn path(self) -> PathBuf {
        match self {
            Self::ThisPc => "::ThisPC".into(),
            Self::Network => "::Network".into(),
            Self::Gallery => "::Gallery".into(),
            Self::Home => "::Home".into(),
        }
    }

    pub fn of(path: &Path) -> Option<Self> {
        // Checked for every tab in every frame, so without building strings.
        match path.to_str()? {
            "::ThisPC" => Some(Self::ThisPc),
            "::Network" => Some(Self::Network),
            "::Gallery" => Some(Self::Gallery),
            "::Home" => Some(Self::Home),
            _ => None,
        }
    }

    /// For the address bar: "This PC" or "network".
    pub fn named(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.title().eq_ignore_ascii_case(text.trim()))
    }

    /// The page that lists this drive or computer, one step up from it.
    pub fn above(path: &Path) -> Option<Self> {
        if Self::of(path).is_some() || winfs::is_wsl(path) || winfs::parent(path).is_some() {
            return None;
        }
        Some(if winfs::is_network(path) { Self::Network } else { Self::ThisPc })
    }
}

const GAP: f32 = 12.0;
const MARGIN: f32 = 20.0;

fn matches(name: &str, filter: &str) -> bool {
    name.to_lowercase().contains(&filter.trim().to_lowercase())
}

fn heading(ui: &mut Ui, text: &str, count: usize) {
    ui.add_space(14.0);
    ui.horizontal(|ui| {
        ui.label(RichText::new(text).size(15.0).strong());
        ui.weak(format_count(count));
    });
    ui.add_space(6.0);
}

fn message(ui: &mut Ui, text: &str) {
    ui.add_space(4.0);
    ui.weak(text);
}

fn card_columns(width: f32, min_width: f32) -> usize {
    (((width + GAP) / (min_width + GAP)) as usize).max(1)
}

/// Lays cards of one size out in rows that fill the width.
fn cards(ui: &mut Ui, count: usize, min_width: f32, height: f32, mut draw: impl FnMut(&mut Ui, usize, Rect)) {
    let width = ui.available_width();
    let columns = card_columns(width, min_width);
    let card = ((width + GAP) / columns as f32 - GAP).min(min_width * 1.45);
    let rows = count.div_ceil(columns);
    let size = vec2(width, rows as f32 * (height + GAP));
    let (area, _) = ui.allocate_exact_size(size, Sense::hover());
    for i in 0..count {
        let (row, column) = ((i / columns) as f32, (i % columns) as f32);
        let min = area.min + vec2(column * (card + GAP), row * (height + GAP));
        let rect = Rect::from_min_size(min, vec2(card, height));
        if ui.is_rect_visible(rect) {
            draw(ui, i, rect);
        }
    }
}

struct Card<'a> {
    id: &'a str,
    title: &'a str,
    note: &'a str,
    icon: Icon,
    icon_size: f32,
    offline: bool,
    selected: bool,
    /// Used and total bytes.
    space: Option<winfs::Space>,
}

impl Card<'_> {
    fn draw(&self, ui: &Ui, rect: Rect) -> Response {
        let response = ui.interact(rect, Id::unique(("card", self.id)), Sense::click());
        response.widget_info(|| {
            egui::WidgetInfo::selected(egui::Role::Button, true, self.selected, self.title)
        });
        let fill = if response.hovered() { theme::colors().hover } else { theme::colors().panel };
        let line = if self.selected { theme::PURPLE } else { theme::colors().line };
        ui.painter().rect(rect, 8.0, fill, Stroke::new(1.0, line), StrokeKind::Inside);

        let icon = Rect::from_center_size(
            pos2(rect.left() + 14.0 + self.icon_size / 2.0, rect.center().y),
            vec2(self.icon_size, self.icon_size),
        );
        icons::paint(ui, icon, self.icon, if self.offline { 0.4 } else { 1.0 });

        let left = icon.right() + 14.0;
        let width = rect.right() - 14.0 - left;
        let color = if self.offline { theme::WEAK } else { theme::TEXT };
        let lines: &[f32] = if self.space.is_some() { &[-22.0, 0.0, 20.0] } else { &[-9.0, 0.0, 11.0] };
        let y = rect.center().y;
        let cut = views::text_elided(ui, left, y + lines[0], width, self.title, 14.0, color);
        if let Some(space) = self.space {
            let bar = Rect::from_min_size(pos2(left, y + lines[1] - 4.0), vec2(width, 8.0));
            ui.painter().rect_filled(bar, 4.0, theme::colors().field);
            let mut used = bar;
            used.set_width((bar.width() * space.used_share()).max(4.0));
            let color = if space.is_low() { theme::RED } else { theme::PURPLE };
            ui.painter().rect_filled(used, 4.0, color);
        }
        let (note, color) =
            if self.offline { ("Offline", theme::WARN) } else { (self.note, theme::WEAK) };
        let cut = views::text_elided(ui, left, y + lines[2], width, note, 12.5, color) || cut;
        if cut {
            return response.on_hover_text(format!("{}\n{note}", self.title));
        }
        response
    }
}

fn open_on_click(response: &Response, path: &Path, pinned: bool, actions: &mut Vec<Action>) {
    open_or(response, path, pinned, None, actions);
}

/// A computer can also have a web page, which goes into its menu.
fn open_or(response: &Response, path: &Path, pinned: bool, web: Option<&str>, actions: &mut Vec<Action>) {
    if response.clicked() {
        actions.push(Action::Navigate(path.into()));
    }
    if response.middle_clicked() {
        actions.push(Action::NewTab(path.into()));
    }
    drag::zone(response, path);
    response.context_menu(|ui| {
        menu::for_place(ui, path, pinned, actions);
        if let Some(web) = web
            && menu::item(ui, Some(Glyph::Open), "Open web page", "", true).clicked()
        {
            actions.push(Action::OpenWeb(web.into()));
        }
    });
}

fn page_area(ui: &mut Ui, name: &str, add: impl FnOnce(&mut Ui)) {
    ScrollArea::vertical().id_salt(name).auto_shrink(false).show(ui, |ui| {
        let width = ui.available_width() - 2.0 * MARGIN;
        ui.horizontal_top(|ui| {
            ui.add_space(MARGIN);
            ui.vertical(|ui| {
                ui.set_width(width);
                add(ui);
                ui.add_space(MARGIN);
            });
        });
    });
}

/// The cards on top of the Home page. The files below them scroll along.
pub struct QuickAccess<'a> {
    pub places: Vec<Drive>,
    pub pinned: &'a HashSet<String>,
    /// Shown below when there are no files.
    pub message: &'a str,
}

impl QuickAccess<'_> {
    const WIDTH: f32 = 220.0;
    const CARD: f32 = 60.0;
    const TITLE: f32 = 44.0;
    const MESSAGE: f32 = 60.0;

    pub fn filter(places: Vec<Drive>, filter: &str) -> Vec<Drive> {
        places.into_iter().filter(|p| matches(&p.label, filter)).collect()
    }

    pub fn height(&self, width: f32) -> f32 {
        let cards = match self.places.len() {
            0 => 0.0,
            n => {
                let rows = n.div_ceil(card_columns(width - 2.0 * MARGIN, Self::WIDTH));
                Self::TITLE + rows as f32 * (Self::CARD + GAP)
            }
        };
        cards + if self.message.is_empty() { 6.0 } else { Self::MESSAGE }
    }

    pub fn draw(&self, ui: &mut Ui, rect: Rect, actions: &mut Vec<Action>) {
        if !self.message.is_empty() {
            let (at, font) = (pos2(rect.center().x, rect.bottom() - 20.0), FontId::proportional(15.0));
            ui.painter().text(at, Align2::CENTER_CENTER, self.message, font, theme::WEAK);
        }
        if self.places.is_empty() {
            return;
        }
        let title = pos2(rect.left() + MARGIN, rect.top() + 24.0);
        ui.painter().text(title, Align2::LEFT_CENTER, "Quick access", FontId::proportional(15.0), theme::TEXT);
        let area = rect.with_min_y(rect.top() + Self::TITLE).shrink2(vec2(MARGIN, 0.0));
        ui.scope_builder(egui::UiBuilder::new().max_rect(area), |ui| {
            cards(ui, self.places.len(), Self::WIDTH, Self::CARD, |ui, i, rect| {
                let place = &self.places[i];
                let above = winfs::parent(&place.path).map(|p| p.to_string_lossy().into_owned());
                let icon = if place.icon == Icon::Folder { icons::folder(ui, &place.path) } else { place.icon };
                let card = Card {
                    id: &place.key,
                    title: &place.label,
                    note: above.as_deref().unwrap_or_default(),
                    icon,
                    icon_size: 36.0,
                    offline: place.offline,
                    selected: false,
                    space: None,
                };
                open_on_click(&card.draw(ui, rect), &place.path, self.pinned.contains(&place.key), actions);
            });
        });
    }
}

pub fn this_pc(
    ui: &mut Ui,
    sidebar: &Sidebar,
    media: &[Device],
    selected: &mut Option<String>,
    filter: &str,
    actions: &mut Vec<Action>,
) {
    let all = sidebar.drives();
    let shown: Vec<&Drive> = all.iter().filter(|d| matches(&d.label, filter)).collect();
    let (drives, locations): (Vec<&Drive>, Vec<&Drive>) =
        shown.into_iter().partition(|d| d.kind == Kind::Drive);
    let media: Vec<&Device> = media.iter().filter(|d| matches(&d.name, filter)).collect();

    let drive_card = |ui: &mut Ui, rect: Rect, drive: &Drive, actions: &mut Vec<Action>| {
        let path = drive.path.to_string_lossy();
        let note = match (drive.space, drive.checking) {
            (Some(space), _) => space.text(),
            (None, true) => "Checking…".into(),
            // A drive that has no space to report, such as a locked one.
            (None, false) => path.clone().into_owned(),
        };
        let card = Card {
            id: &drive.key,
            title: &drive.label,
            note: &note,
            icon: drive.icon,
            icon_size: 60.0,
            offline: drive.offline,
            selected: false,
            space: drive.space.filter(|_| !drive.offline),
        };
        let response = card.draw(ui, rect);
        open_on_click(&response, &drive.path, sidebar.pinned.contains(&drive.key), actions);
    };

    page_area(ui, "this pc", |ui| {
        heading(ui, "Devices and drives", drives.len());
        cards(ui, drives.len(), 300.0, 92.0, |ui, i, rect| drive_card(ui, rect, drives[i], actions));
        if drives.is_empty() {
            message(ui, if filter.is_empty() { "Loading…" } else { "Nothing matches the filter" });
        }

        heading(ui, "Network locations", locations.len() + media.len());
        cards(ui, locations.len() + media.len(), 300.0, 92.0, |ui, i, rect| {
            if let Some(drive) = locations.get(i) {
                return drive_card(ui, rect, drive, actions);
            }
            let device = media[i - locations.len()];
            device_card(ui, rect, device, "Media device", false, 60.0, selected, actions);
        });
        if locations.is_empty() && media.is_empty() {
            message(ui, "None");
        }
    });
}

/// A device without folders: a click shows its details.
#[expect(clippy::too_many_arguments)]
fn device_card(
    ui: &Ui,
    rect: Rect,
    device: &Device,
    note: &str,
    offline: bool,
    icon_size: f32,
    selected: &mut Option<String>,
    actions: &mut Vec<Action>,
) {
    let card = Card {
        id: &device.id,
        title: &device.name,
        note,
        icon: device.icon,
        icon_size,
        offline,
        selected: selected.as_ref() == Some(&device.id),
        space: None,
    };
    let response = card.draw(ui, rect);
    if response.clicked() || response.secondary_clicked() {
        *selected = Some(device.id.clone());
    }
    if let Some(web) = &device.web {
        response.context_menu(|ui| {
            menu::prepare(ui);
            if menu::item(ui, Some(Glyph::Open), "Open web page", "", true).clicked() {
                actions.push(Action::OpenWeb(web.clone()));
            }
        });
    }
}

pub fn network(
    ui: &mut Ui,
    network: &Network,
    sidebar: &Sidebar,
    selected: &mut Option<String>,
    filter: &str,
    actions: &mut Vec<Action>,
) {
    page_area(ui, "network", |ui| {
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Network").size(20.0).strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let button = egui::Button::new("Refresh").fill(theme::colors().hover);
                let button = ui.add_enabled(!network.searching(), button);
                if button.on_disabled_hover_text("Windows is still searching").clicked() {
                    actions.push(Action::Refresh);
                }
                if network.searching() {
                    ui.weak("Searching…");
                }
            });
        });

        let mut any = false;
        for group in Group::ALL {
            let mut devices = network.devices(group);
            devices.retain(|(d, _)| matches(&d.name, filter));
            if devices.is_empty() {
                continue;
            }
            any = true;
            heading(ui, group.title(), devices.len());
            cards(ui, devices.len(), 240.0, 68.0, |ui, i, rect| {
                let (device, gone) = devices[i];
                let Some(path) = &device.path else {
                    let note = if device.ip.is_empty() { group.title() } else { &device.ip };
                    return device_card(ui, rect, device, note, gone, 42.0, selected, actions);
                };
                let key = winfs::path_key(path);
                let path_text = path.to_string_lossy();
                let card = Card {
                    id: &device.id,
                    title: &device.name,
                    note: &path_text,
                    icon: device.icon,
                    icon_size: 42.0,
                    offline: gone || sidebar.is_offline(&key),
                    selected: false,
                    space: None,
                };
                let response = card.draw(ui, rect);
                let web = network.web_page(device);
                open_or(&response, path, sidebar.pinned.contains(&key), web, actions);
            });
        }
        if !any {
            ui.add_space(20.0);
            message(ui, match (filter.is_empty(), network.searching()) {
                (false, _) => "Nothing matches the filter",
                (_, true) => "Windows is looking for devices…",
                _ => "No devices found. Check that network discovery is turned on in Windows.",
            });
        }
    });
}

/// Everything Windows knows about a device, for the pane on the right.
pub fn device_details(ui: &mut Ui, device: &Device, offline: bool, actions: &mut Vec<Action>) {
    ui.add_space(12.0);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 110.0), Sense::hover());
    let icon = Rect::from_center_size(rect.center(), vec2(96.0, 96.0));
    icons::paint(ui, icon, device.icon, if offline { 0.4 } else { 1.0 });
    ui.add_space(6.0);
    ui.add(egui::Label::new(RichText::new(&device.name).size(15.0).strong()).wrap());
    if offline {
        ui.colored_label(theme::WARN, "Offline");
        ui.weak("Not found in the last search.");
    }
    ui.add_space(6.0);
    for (name, value) in &device.facts {
        ui.weak(*name);
        ui.add(egui::Label::new(value).wrap().selectable(true));
        ui.add_space(4.0);
    }
    ui.add_space(6.0);
    match &device.web {
        Some(web) => {
            let button = egui::Button::new("Open web page").fill(theme::PURPLE);
            if ui.add(button).on_hover_text(web).clicked() {
                actions.push(Action::OpenWeb(web.clone()));
            }
        }
        None => {
            ui.weak("Windows provides no web page for this device.");
        }
    }
}

/// Shown instead of a folder that needs a login.
pub fn sign_in(ui: &mut Ui, path: &Path, waiting: bool, actions: &mut Vec<Action>) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 150.0), Sense::hover());
    icons::paint(ui, Rect::from_center_size(rect.center() + vec2(0.0, 24.0), vec2(80.0, 80.0)), Icon::FolderNetwork, 1.0);
    let at = pos2(rect.center().x, rect.bottom());
    let text = if waiting { "Waiting for the Windows login window…" } else { "This location needs a user name and password" };
    ui.painter().text(at, Align2::CENTER_CENTER, text, FontId::proportional(15.0), theme::TEXT);
    ui.add_space(20.0);
    if waiting {
        ui.ctx().request_repaint_after(Duration::from_secs(1));
        return;
    }
    ui.vertical_centered(|ui| {
        if ui.add(egui::Button::new("Sign in").fill(theme::PURPLE)).clicked() {
            actions.push(Action::SignIn(path.into()));
        }
        ui.weak("Windows asks for it. FastFiles never sees your password.");
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_and_paths() {
        for page in Page::ALL {
            assert_eq!(Page::of(&page.path()), Some(page));
            assert_eq!(Page::named(page.title()), Some(page));
            assert_eq!(Page::above(&page.path()), None);
        }
        let above = |path: &str| Page::above(Path::new(path));
        assert_eq!(above("C:\\"), Some(Page::ThisPc));
        assert_eq!(above(r"C:\Windows"), None);
        assert_eq!(above(r"\\nas"), Some(Page::Network));
        assert_eq!(above(r"\\nas\media"), None);
        assert_eq!(above(r"\\wsl.localhost"), None);
    }
}

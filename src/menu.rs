//! The commands for files, when they are possible, and the right-click menus.

use std::path::Path;

use eframe::egui::{self, Align2, FontId, Response, Sense, Stroke, Ui, pos2, vec2};

use crate::app::Action;
use crate::folder::ItemId;
use crate::glyphs::{self, Glyph};
use crate::tab::Tab;
use crate::theme;
use crate::views::Around;
use crate::winfs::path_key;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Command {
    NewFolder,
    NewText,
    Cut,
    Copy,
    Paste,
    Rename,
    Share,
    Delete,
    DeleteForever,
    OpenWith,
    CopyPath,
    Terminal,
    Properties,
    MoreOptions,
    Undo,
    SelectAll,
}

impl Command {
    pub fn label(self) -> &'static str {
        match self {
            Self::NewFolder => "Folder",
            Self::NewText => "Text document",
            Self::Cut => "Cut",
            Self::Copy => "Copy",
            Self::Paste => "Paste",
            Self::Rename => "Rename",
            Self::Share => "Share",
            Self::Delete => "Delete",
            Self::DeleteForever => "Delete permanently",
            Self::OpenWith => "Open with…",
            Self::CopyPath => "Copy path",
            Self::Terminal => "Open in Terminal",
            Self::Properties => "Properties",
            Self::MoreOptions => "Show more options",
            Self::Undo => "Undo",
            Self::SelectAll => "Select all",
        }
    }

    pub fn keys(self) -> &'static str {
        match self {
            Self::NewFolder => "Ctrl+Shift+N",
            Self::Cut => "Ctrl+X",
            Self::Copy => "Ctrl+C",
            Self::Paste => "Ctrl+V",
            Self::Rename => "F2",
            Self::Delete => "Del",
            Self::DeleteForever => "Shift+Del",
            Self::CopyPath => "Ctrl+Shift+C",
            Self::Properties => "Alt+Enter",
            Self::Undo => "Ctrl+Z",
            Self::SelectAll => "Ctrl+A",
            Self::NewText | Self::Share | Self::OpenWith | Self::Terminal | Self::MoreOptions => "",
        }
    }

    pub fn glyph(self) -> Glyph {
        match self {
            Self::NewFolder | Self::NewText => Glyph::New,
            Self::Cut => Glyph::Cut,
            Self::Copy => Glyph::Copy,
            Self::Paste => Glyph::Paste,
            Self::Rename => Glyph::Rename,
            Self::Share => Glyph::Share,
            Self::Delete | Self::DeleteForever => Glyph::Delete,
            Self::OpenWith => Glyph::View,
            Self::CopyPath => Glyph::CopyPath,
            Self::Terminal => Glyph::Terminal,
            Self::Properties => Glyph::Properties,
            Self::MoreOptions => Glyph::More,
            Self::Undo => Glyph::Back,
            Self::SelectAll => Glyph::Grid,
        }
    }

    /// "Rename (F2)"
    pub fn tip(self) -> String {
        match self.keys() {
            "" => self.label().into(),
            keys => format!("{} ({keys})", self.label()),
        }
    }
}

/// What decides which commands are possible right now.
#[derive(Clone, Copy, Default, Debug)]
pub struct Ability {
    /// A real folder is open, so something can be put into it.
    pub place: bool,
    /// The Gallery or a real folder, as opposed to cards.
    pub files: bool,
    /// The items are shared folders, which are not ours to change.
    pub fixed: bool,
    pub selected: usize,
    pub any_folder: bool,
    pub any_sequence: bool,
    pub clipboard: bool,
    pub undo: bool,
}

impl Ability {
    pub fn allows(self, command: Command) -> bool {
        let one = self.selected == 1;
        match command {
            Command::NewFolder | Command::NewText => self.place,
            Command::Paste => self.place && self.clipboard,
            Command::Copy => self.selected > 0,
            Command::Cut | Command::Delete | Command::DeleteForever => self.selected > 0 && !self.fixed,
            // A sequence has as many names as frames.
            Command::Rename => one && !self.any_sequence && !self.fixed,
            // Windows shares files only.
            Command::Share => self.selected > 0 && !self.any_folder,
            Command::OpenWith => one && !self.any_folder,
            Command::CopyPath | Command::Properties | Command::MoreOptions => self.place || self.selected > 0,
            Command::Terminal => self.place || (one && self.any_folder),
            Command::Undo => self.undo,
            Command::SelectAll => self.files,
        }
    }
}

const ROW: f32 = 32.0;
pub const WIDTH: f32 = 256.0;

/// A line of a menu. Closes the menu when clicked.
pub fn item(ui: &mut Ui, glyph: Option<Glyph>, label: &str, keys: &str, enabled: bool) -> Response {
    let response = line(ui, label, keys, enabled, None);
    if let Some(glyph) = glyph {
        let color = glyphs::tint(enabled, response.hovered());
        glyphs::paint(ui, response.rect.left_center() + vec2(18.0, 1.0), 17.0, glyph, color);
    }
    if response.clicked() {
        ui.close();
    }
    response
}

/// A line that can be switched on. The menu stays open.
pub fn check(ui: &mut Ui, label: &str, on: bool) -> Response {
    let response = line(ui, label, "", true, Some(on));
    if on {
        let at = response.rect.left_center() + vec2(18.0, 0.0);
        let points = [vec2(-5.0, 0.0), vec2(-1.5, 3.5), vec2(5.0, -4.0)].map(|v| at + v);
        ui.painter().add(egui::Shape::line(points.to_vec(), Stroke::new(1.8, theme::LIGHT)));
    }
    response
}

fn line(ui: &mut Ui, label: &str, keys: &str, enabled: bool, on: Option<bool>) -> Response {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width().max(WIDTH), ROW), sense);
    response.widget_info(|| match on {
        Some(on) => egui::WidgetInfo::selected(egui::Role::CheckBox, enabled, on, label),
        None => egui::WidgetInfo::labeled(egui::Role::Button, enabled, label),
    });
    if enabled && (response.hovered() || response.has_focus()) {
        ui.painter().rect_filled(rect, 6.0, theme::SELECTED);
    }
    let y = rect.center().y;
    let color = if enabled { theme::TEXT } else { theme::OFF };
    ui.painter().text(pos2(rect.left() + 38.0, y), Align2::LEFT_CENTER, label, FontId::proportional(14.0), color);
    if !keys.is_empty() {
        let color = if enabled { theme::WEAK } else { theme::OFF };
        ui.painter().text(pos2(rect.right() - 10.0, y), Align2::RIGHT_CENTER, keys, FontId::proportional(12.5), color);
    }
    response
}

pub fn divider(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width().max(WIDTH), 9.0), Sense::hover());
    let y = rect.center().y.round() + 0.5;
    ui.painter().hline(rect.x_range().shrink(6.0), y, Stroke::new(1.0, theme::colors().edge));
}

pub fn caption(ui: &mut Ui, text: &str) {
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.add_space(12.0);
        ui.label(egui::RichText::new(text).size(12.0).color(theme::WEAK));
    });
}

pub fn command(ui: &mut Ui, command: Command, can: Ability, actions: &mut Vec<Action>) {
    if item(ui, Some(command.glyph()), command.label(), command.keys(), can.allows(command)).clicked() {
        actions.push(Action::Do(command));
    }
}

/// Every menu starts with this, so that all of them look the same.
pub fn prepare(ui: &mut Ui) {
    ui.set_width(WIDTH);
    ui.spacing_mut().item_spacing.y = 1.0;
}

/// The icons on top of the menu of a file.
fn icon_row(ui: &mut Ui, can: Ability, actions: &mut Vec<Action>) {
    const ROW: [Command; 5] =
        [Command::Cut, Command::Copy, Command::Rename, Command::Share, Command::Delete];
    let (rect, _) = ui.allocate_exact_size(vec2(WIDTH, 38.0), Sense::hover());
    let step = rect.width() / ROW.len() as f32;
    for (i, command) in ROW.into_iter().enumerate() {
        let center = pos2(rect.left() + step * (i as f32 + 0.5), rect.center().y);
        let area = egui::Rect::from_center_size(center, vec2(40.0, 34.0));
        let enabled = can.allows(command);
        let sense = if enabled { Sense::click() } else { Sense::hover() };
        let response = ui.interact(area, ui.scope_id().with(("icon row", i)), sense);
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, command.label()));
        if enabled && response.hovered() {
            ui.painter().rect_filled(area, 6.0, theme::SELECTED);
        }
        glyphs::paint(ui, center, 18.0, command.glyph(), glyphs::tint(enabled, response.hovered()));
        if response.clicked() {
            actions.push(Action::Do(command));
            ui.close();
        }
        response.on_hover_text(command.tip());
    }
}

/// For the selected files, of which `id` was clicked.
pub fn for_items(ui: &mut Ui, tab: &Tab, id: ItemId, around: Around, actions: &mut Vec<Action>) {
    let can = around.can;
    prepare(ui);
    icon_row(ui, can, actions);
    divider(ui);
    let is_dir = tab.folder.entry(id).is_dir();
    if item(ui, Some(Glyph::Open), "Open", "Enter", true).clicked() {
        actions.push(Action::Open(id));
    }
    if item(ui, Some(Glyph::View), "Preview", "Space", true).clicked() {
        actions.push(Action::Preview);
    }
    command(ui, Command::OpenWith, can, actions);
    if item(ui, Some(Glyph::NewTab), "Open in new tab", "", is_dir).clicked() {
        actions.push(Action::NewTab(tab.folder.open_path(id)));
    }
    if item(ui, Some(Glyph::NewWindow), "Open in new window", "", is_dir).clicked() {
        actions.push(Action::NewWindow(tab.folder.open_path(id)));
    }
    let path = tab.folder.open_path(id);
    if tab.folder.is_collection() && item(ui, Some(Glyph::Up), "Open file location", "", true).clicked() {
        actions.push(Action::Locate(path.clone()));
    }
    divider(ui);
    if is_dir {
        pin(ui, &path, around.pinned.contains(&path_key(&path)), actions);
    } else if tab.folder.sequence(id).is_none() {
        let favorite = around.favorites.contains(&path_key(&path));
        let label = if favorite { "Remove from Favorites" } else { "Add to Favorites" };
        if item(ui, Some(Glyph::Star), label, "", true).clicked() {
            actions.push(Action::Favorite(path, !favorite));
        }
    }
    command(ui, Command::CopyPath, can, actions);
    if let Some(sequence) = tab.folder.sequence(id)
        && !sequence.found.missing.is_empty()
        && item(ui, Some(Glyph::Sequence), "Copy missing frames", "", true).clicked()
    {
        ui.ctx().copy_text(sequence.found.missing_text());
    }
    command(ui, Command::Terminal, can, actions);
    divider(ui);
    command(ui, Command::Properties, can, actions);
    command(ui, Command::MoreOptions, can, actions);
}

/// For the empty space of a folder.
pub fn for_folder(ui: &mut Ui, can: Ability, actions: &mut Vec<Action>) {
    prepare(ui);
    let new = |ui: &mut Ui, what: Command, label, actions: &mut Vec<Action>| {
        if item(ui, Some(Glyph::New), label, what.keys(), can.allows(what)).clicked() {
            actions.push(Action::Do(what));
        }
    };
    new(ui, Command::NewFolder, "New folder", actions);
    new(ui, Command::NewText, "New text document", actions);
    divider(ui);
    for what in [Command::Paste, Command::Undo, Command::SelectAll] {
        command(ui, what, can, actions);
    }
    if item(ui, Some(Glyph::Refresh), "Refresh", "F5", true).clicked() {
        actions.push(Action::Refresh);
    }
    divider(ui);
    for what in [Command::CopyPath, Command::Terminal] {
        command(ui, what, can, actions);
    }
    divider(ui);
    for what in [Command::Properties, Command::MoreOptions] {
        command(ui, what, can, actions);
    }
}

/// For a drive, a share or a folder in the sidebar.
pub fn for_place(ui: &mut Ui, path: &Path, pinned: bool, actions: &mut Vec<Action>) {
    prepare(ui);
    if item(ui, Some(Glyph::Open), "Open", "", true).clicked() {
        actions.push(Action::Navigate(path.into()));
    }
    if item(ui, Some(Glyph::NewTab), "Open in new tab", "", true).clicked() {
        actions.push(Action::NewTab(path.into()));
    }
    if item(ui, Some(Glyph::NewWindow), "Open in new window", "", true).clicked() {
        actions.push(Action::NewWindow(path.into()));
    }
    if crate::pages::Page::of(path).is_some() {
        return;
    }
    divider(ui);
    pin(ui, path, pinned, actions);
    if item(ui, Some(Glyph::CopyPath), "Copy path", "", true).clicked() {
        ui.ctx().copy_text(path.to_string_lossy().into_owned());
    }
}

fn pin(ui: &mut Ui, path: &Path, pinned: bool, actions: &mut Vec<Action>) {
    let label = if pinned { "Unpin from Quick access" } else { "Pin to Quick access" };
    if item(ui, Some(Glyph::Pin), label, "", true).clicked() {
        actions.push(if pinned { Action::Unpin(path.into()) } else { Action::Pin(path.into()) });
    }
}

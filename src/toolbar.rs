//! Everything above the files: tabs in the title bar, the address row, and the
//! row of commands.

use std::path::PathBuf;

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Id, Key, Layout, PointerButton, Pos2, Rect,
    Response, RichText, ScrollArea, Sense, Stroke, StrokeKind, TextEdit, Ui, ViewportCommand, pos2,
    vec2,
};

use crate::app::{Action, FastFiles, filter_id, home, set_cursor};
use crate::folder::{FileKind, GroupBy, SortBy};
use crate::glyphs::{self, Glyph};
use crate::icons::{self, Icon};
use crate::menu::{self, Ability, Command};
use crate::pages::Page;
use crate::tab::folder_label;
use crate::{drag, theme, views, window, winfs};

pub const TITLE_BAR: f32 = 46.0;
const BUTTON: f32 = 36.0;
const MARGIN: f32 = 12.0;
const WINDOW_BUTTON: f32 = 44.0;

/// A button with an icon.
struct Tool<'a> {
    glyph: Glyph,
    label: &'a str,
    tip: String,
    /// Show the label.
    text: bool,
    enabled: bool,
    /// Switched on.
    on: bool,
    /// Opens a menu.
    arrow: bool,
    /// The purple one.
    main: bool,
}

impl<'a> Tool<'a> {
    fn new(glyph: Glyph, label: &'a str) -> Self {
        Self { glyph, label, tip: label.into(), text: false, enabled: true, on: false, arrow: false, main: false }
    }

    fn width(&self, ui: &Ui) -> f32 {
        let mut width = 40.0;
        if self.text {
            let font = FontId::proportional(14.5);
            width += ui.painter().layout_no_wrap(self.label.into(), font, theme::TEXT).size().x + 8.0;
        }
        if self.arrow { width + 18.0 } else { width }
    }

    fn show(self, ui: &Ui, rect: Rect) -> Response {
        let sense = if self.enabled { Sense::click() } else { Sense::hover() };
        let response = ui.interact(rect, Id::unique(("tool", self.label)), sense);
        response.widget_info(|| {
            egui::WidgetInfo::selected(egui::Role::Button, self.enabled, self.on, self.label)
        });
        let hovered = self.enabled && response.hovered();
        let fill = match (self.main, self.on && self.enabled, hovered) {
            (true, _, false) => theme::PURPLE,
            (true, _, true) => theme::PURPLE_HOVER,
            (_, true, _) => theme::SELECTED,
            (_, _, true) => theme::colors().raised,
            _ => Color32::TRANSPARENT,
        };
        ui.painter().rect_filled(rect, 8.0, fill);
        let color = match (self.main, self.on && self.enabled) {
            (true, _) => Color32::WHITE,
            (_, true) => theme::LIGHT,
            _ => glyphs::tint(self.enabled, hovered),
        };
        let y = rect.center().y;
        let x = if self.text || self.arrow { rect.left() + 20.0 } else { rect.center().x };
        glyphs::paint(ui, pos2(x, y), 18.0, self.glyph, color);
        if self.text {
            let font = FontId::proportional(14.5);
            ui.painter().text(pos2(rect.left() + 38.0, y), Align2::LEFT_CENTER, self.label, font, color);
        }
        if self.arrow {
            glyphs::paint(ui, pos2(rect.right() - 16.0, y), 12.0, Glyph::ChevronDown, color.gamma_multiply(0.8));
        }
        response.on_hover_text(self.tip)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Slot {
    New,
    Do(Command),
    Sort,
    View,
    Filter,
    Line,
    More,
}

fn vertical_line(ui: &Ui, x: f32, y: f32) {
    ui.painter().vline(x, y - 11.0..=y + 11.0, Stroke::new(1.0, theme::colors().edge));
}

impl FastFiles {
    /// The title bar. Windows still moves, resizes and snaps the window by it,
    /// see `window::set_title_bar`.
    pub(crate) fn title_bar(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let bar = ui.max_rect();
        glyphs::app_icon(ui, pos2(bar.left() + 23.0, bar.center().y), 22.0);

        let buttons = bar.with_min_x(bar.right() - 3.0 * WINDOW_BUTTON);
        // Some empty space always stays, to move the window by.
        let room = buttons.left() - 48.0 - (bar.left() + 47.0) - 36.0;
        let strip = Rect::from_min_size(pos2(bar.left() + 47.0, bar.top() + 9.0), vec2(room, bar.height() - 9.0));
        let end = self.tabs_in(ui, strip, actions);

        let plus = Rect::from_center_size(pos2(end + 19.0, strip.center().y - 1.0), vec2(32.0, 30.0));
        let response = ui.interact(plus, Id::unique("new tab"), Sense::click());
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "New tab"));
        if response.hovered() {
            ui.painter().rect_filled(plus, 6.0, theme::colors().raised);
        }
        glyphs::paint(ui, plus.center(), 16.0, Glyph::NewTab, glyphs::tint(true, response.hovered()));
        if response.on_hover_text("New tab (Ctrl+T)").clicked() {
            actions.push(Action::NewTab(home()));
        }

        let maximize = self.window_buttons(ui, buttons);
        let scale = ui.ctx().pixels_per_point();
        let tabs = strip.with_max_x(end);
        window::set_title_bar(window::TitleBar::new(bar.height(), &[tabs, plus, buttons], maximize, scale));
    }

    fn window_buttons(&mut self, ui: &Ui, area: Rect) -> Rect {
        let maximized = ui.input(|i| i.viewport().maximized).unwrap_or(false);
        let mut maximize = Rect::NOTHING;
        let names = ["Minimize", if maximized { "Restore" } else { "Maximize" }, "Close"];
        for (i, name) in names.into_iter().enumerate() {
            let min = pos2(area.left() + i as f32 * WINDOW_BUTTON, area.top());
            let rect = Rect::from_min_size(min, vec2(WINDOW_BUTTON, area.height()));
            let response = ui.interact(rect, Id::unique(("window button", i)), Sense::click());
            response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, name));
            let hovered = response.hovered() || (i == 1 && window::over_maximize());
            if hovered {
                let fill = if i == 2 { theme::CLOSE } else { theme::colors().raised };
                ui.painter().rect_filled(rect, 0.0, fill);
            }
            let line = Stroke::new(1.2, if hovered { Color32::WHITE } else { theme::ICON });
            let c = pos2(rect.center().x.round() + 0.5, rect.center().y.round() + 0.5);
            let painter = ui.painter();
            let square = |at: Pos2, side: f32| {
                painter.rect_stroke(Rect::from_center_size(at, vec2(side, side)), 2.0, line, StrokeKind::Middle);
            };
            match i {
                0 => _ = painter.hline(c.x - 6.0..=c.x + 6.0, c.y, line),
                1 if maximized => {
                    square(c + vec2(-1.0, 1.0), 9.0);
                    let points = [vec2(-2.5, -5.5), vec2(5.5, -5.5), vec2(5.5, 2.5)].map(|v| c + v);
                    painter.add(egui::Shape::line(points.to_vec(), line));
                }
                1 => square(c, 11.0),
                _ => {
                    painter.line_segment([c - vec2(5.5, 5.5), c + vec2(5.5, 5.5)], line);
                    painter.line_segment([c + vec2(-5.5, 5.5), c + vec2(5.5, -5.5)], line);
                }
            }
            if i == 1 {
                maximize = rect;
            }
            if response.clicked() {
                ui.ctx().send_viewport_cmd(match i {
                    0 => ViewportCommand::Minimized(true),
                    1 => ViewportCommand::Maximized(!maximized),
                    _ => ViewportCommand::Close,
                });
            }
        }
        maximize
    }

    /// Returns where the last tab ends.
    fn tabs_in(&mut self, ui: &mut Ui, strip: Rect, actions: &mut Vec<Action>) -> f32 {
        const GAP: f32 = 3.0;
        const SMALLEST: f32 = 44.0;
        // More tabs than fit: show those around the current one.
        let fits = ((strip.width() / SMALLEST) as usize).max(1);
        let count = self.tabs.len().min(fits);
        let first = (self.active + 1).saturating_sub(count);
        let step = (strip.width() / count as f32).min(200.0 + GAP);
        let width = step - GAP;
        let slot = |i: usize| strip.left() + (i - first) as f32 * step;

        // The dragged tab follows the mouse and swaps places with those it passes.
        if let Some((id, grab)) = self.drag_tab {
            let pointer = ui.input(|i| i.pointer.latest_pos().filter(|_| i.pointer.any_down()));
            match (pointer, self.tabs.iter().position(|t| t.id == id)) {
                (Some(pointer), Some(from)) => {
                    let at = ((pointer.x - grab + width / 2.0 - strip.left()) / step).max(0.0) as usize;
                    let to = (first + at).min(first + count - 1);
                    if to != from {
                        let tab = self.tabs.remove(from);
                        self.tabs.insert(to, tab);
                        self.active = to;
                    }
                }
                _ => self.drag_tab = None,
            }
        }

        let mut order: Vec<usize> = (first..first + count).collect();
        if let Some((id, _)) = self.drag_tab {
            // Drawn last, in front of the others.
            order.sort_by_key(|&i| self.tabs[i].id == id);
        }
        let several = self.tabs.len() > 1;
        for i in order {
            let id = self.tabs[i].id;
            let mut left = slot(i);
            if let Some((_, grab)) = self.drag_tab.filter(|(dragged, _)| *dragged == id)
                && let Some(pointer) = ui.input(|i| i.pointer.latest_pos())
            {
                left = (pointer.x - grab).clamp(strip.left(), slot(first + count - 1));
            }
            let rect = Rect::from_min_size(pos2(left, strip.top()), vec2(width, strip.height()));
            let path = self.tabs[i].path.clone();
            let title = self.sidebar.name_of(&path).map_or_else(|| self.tabs[i].title(), String::from);
            let response = ui.interact(rect, Id::unique(("tab", id)), Sense::click_and_drag());
            let active = i == self.active;
            response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Tab, true, active, &title));
            let over = ui.rect_contains_pointer(rect);
            let fill = match (active, over) {
                (true, _) => theme::colors().tab,
                (_, true) => theme::colors().tab_hover,
                _ => Color32::TRANSPARENT,
            };
            let round = CornerRadius { nw: 9, ne: 9, sw: 0, se: 0 };
            ui.painter().rect_filled(rect, round, fill);

            let y = rect.center().y;
            let icon = Rect::from_center_size(pos2(rect.left() + 22.0, y), vec2(18.0, 18.0));
            icons::paint(ui, icon, self.icon_of(ui, &path), 1.0);
            let with_close = several && (active || over) && width > 80.0;
            let left = icon.right() + 8.0;
            let right = rect.right() - if with_close { 30.0 } else { 8.0 };
            if right - left > 14.0 {
                let color = if active { theme::TEXT } else { theme::WEAK };
                views::text_elided(ui, left, y, right - left, &title, 14.0, color);
            }
            if with_close {
                let area = Rect::from_center_size(pos2(rect.right() - 17.0, y), vec2(22.0, 22.0));
                let close = ui.interact(area, Id::unique(("close tab", id)), Sense::click());
                close.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Close {title}"))
                });
                if close.hovered() {
                    ui.painter().rect_filled(area, 5.0, theme::colors().edge);
                }
                glyphs::paint(ui, area.center(), 13.0, Glyph::CloseTab, glyphs::tint(true, close.hovered()));
                if close.on_hover_text("Close tab (Ctrl+W)").clicked() {
                    actions.push(Action::CloseTab(i));
                }
            }

            // Chrome and Edge switch on press, which also makes dragging feel right.
            let pressed = response.is_pointer_button_down_on()
                && ui.input(|i| i.pointer.button_pressed(PointerButton::Primary));
            if pressed || response.clicked() {
                actions.push(Action::SelectTab(i));
            }
            if response.drag_started_by(PointerButton::Primary)
                && let Some(press) = ui.input(|i| i.pointer.press_origin())
            {
                self.drag_tab = Some((id, press.x - rect.left()));
            }
            if response.middle_clicked() {
                actions.push(Action::CloseTab(i));
            }
            drag::zone(&response, &path);
            if drag::held_over(ui.ctx(), rect, id) && !active {
                actions.push(Action::SelectTab(i));
            }
            if self.drag_tab.is_none() {
                let tip = Page::of(&path).map_or_else(|| path.to_string_lossy().into_owned(), |p| p.title().into());
                response.on_hover_text(tip);
            }
        }
        strip.left() + count as f32 * step - GAP
    }

    /// The picture for a tab and for the start of the address.
    fn icon_of(&self, ui: &Ui, path: &std::path::Path) -> Icon {
        match Page::of(path) {
            Some(Page::ThisPc) => return Icon::ThisPc,
            Some(Page::Network) => return Icon::Network,
            Some(Page::Gallery) => return Icon::Gallery,
            Some(Page::Home) => return Icon::Home,
            None => {}
        }
        self.sidebar.icon_of(path).unwrap_or_else(|| {
            if winfs::is_wsl(path) {
                Icon::Linux
            } else if winfs::is_network(path) {
                if winfs::parent(path).is_some() { Icon::FolderNetwork } else { Icon::NasServer }
            } else if winfs::parent(path).is_none() {
                Icon::Drive
            } else {
                icons::folder(ui, path)
            }
        })
    }

    /// Back, forward, up, refresh, the address, and the search box.
    pub(crate) fn address_row(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let row = ui.max_rect();
        let y = row.top() + 8.0;
        let tab = &self.tabs[self.active];
        let above = winfs::parent(&tab.path).is_some() || Page::above(&tab.path).is_some();
        let buttons = [
            (Glyph::Back, "Back", "Back (Alt+Left)", tab.can_go_back(), Action::Back),
            (Glyph::Forward, "Forward", "Forward (Alt+Right)", tab.can_go_forward(), Action::Forward),
            (Glyph::Up, "Up", "Up (Alt+Up)", above, Action::Up),
            (Glyph::Refresh, "Refresh", "Refresh (F5)", true, Action::Refresh),
        ];
        let mut x = row.left() + MARGIN;
        for (glyph, label, tip, enabled, action) in buttons {
            let rect = Rect::from_min_size(pos2(x, y), vec2(BUTTON, BUTTON));
            let tool = Tool { tip: tip.into(), enabled, ..Tool::new(glyph, label) };
            if tool.show(ui, rect).clicked() {
                actions.push(action);
            }
            x += 40.0;
        }
        x += 8.0;
        let right = row.right() - MARGIN;
        let search = ((right - x) * 0.25).clamp(130.0, 270.0);
        self.search_box(ui, Rect::from_min_max(pos2(right - search, y), pos2(right, y + BUTTON)));
        self.address_bar(ui, Rect::from_min_max(pos2(x, y), pos2(right - search - MARGIN, y + BUTTON)), actions);
    }

    fn search_box(&mut self, ui: &mut Ui, rect: Rect) {
        let env = self.env.clone();
        let path = self.tabs[self.active].path.clone();
        let place = self.sidebar.name_of(&path).map_or_else(|| folder_label(&path), String::from);
        let tab = &mut self.tabs[self.active];
        let id = filter_id(tab.id);
        let focused = ui.memory(|m| m.has_focus(id));
        field(ui, rect, focused);
        glyphs::paint(ui, pos2(rect.left() + 20.0, rect.center().y), 16.0, Glyph::Search, theme::WEAK);
        let mut inner = rect.shrink2(vec2(0.0, 6.0));
        inner.min.x += 34.0;
        inner.max.x -= if tab.params.filter.is_empty() { 8.0 } else { 34.0 };
        let hint = RichText::new(format!("Search {place}")).color(theme::WEAK);
        let edit = TextEdit::singleline(&mut tab.params.filter)
            .id(id)
            .hint_text(hint)
            .font(FontId::proportional(14.0))
            .align(egui::Align2::LEFT_CENTER)
            .frame(egui::Frame::NONE);
        let response = ui.put(inner, edit);
        let mut changed = response.changed();
        if !tab.params.filter.is_empty() {
            let area = Rect::from_center_size(pos2(rect.right() - 18.0, rect.center().y), vec2(24.0, 24.0));
            let clear = ui.interact(area, Id::unique("clear search"), Sense::click());
            clear.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Clear search"));
            glyphs::paint(ui, area.center(), 14.0, Glyph::CloseTab, glyphs::tint(true, clear.hovered()));
            if clear.clicked() {
                tab.params.filter.clear();
                changed = true;
            }
        }
        // An item that was picked with the arrow keys is opened instead.
        let enter = response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        let deeper = enter && tab.search.is_none() && tab.selected_count() == 0;
        response.on_hover_text("Finds names in this folder while you type. Press Enter to search subfolders too.");
        if changed {
            tab.update_view(&env);
        }
        if deeper {
            tab.search_subfolders(&env);
        }
    }

    fn address_bar(&mut self, ui: &mut Ui, rect: Rect, actions: &mut Vec<Action>) {
        if let Some(text) = &mut self.address {
            field(ui, rect, true);
            let id = Id::unique("address");
            let edit = TextEdit::singleline(text)
                .id(id)
                .font(FontId::proportional(14.5))
                .align(egui::Align2::LEFT_CENTER)
                .frame(egui::Frame::NONE);
            let response = ui.put(rect.shrink2(vec2(12.0, 6.0)), edit);
            if std::mem::take(&mut self.focus_address) {
                response.request_focus();
                set_cursor(ui.ctx(), id, 0, text.chars().count());
            } else if response.lost_focus() {
                if ui.input(|i| i.key_pressed(Key::Enter))
                    && let Some(path) = Page::named(text).map(Page::path).or_else(|| winfs::parse_typed_path(text))
                {
                    actions.push(Action::Navigate(path));
                }
                self.address = None;
            }
            return;
        }

        let bar = ui.interact(rect, Id::unique("address bar"), Sense::click());
        bar.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Address bar"));
        field(ui, rect, false);
        // Long paths leave some room on the right, to click for editing.
        let mut inner = rect.shrink2(vec2(8.0, 3.0));
        inner.max.x -= 32.0;
        let path = self.tabs[self.active].path.clone();
        let (first, icon): (Option<PathBuf>, Icon) = match Page::of(&path) {
            Some(_) => (None, self.icon_of(ui, &path)),
            None if winfs::is_wsl(&path) => (None, Icon::Linux),
            None if winfs::is_network(&path) => (Some(Page::Network.path()), Icon::Network),
            None => (Some(Page::ThisPc.path()), Icon::ThisPc),
        };
        let parts: Vec<(PathBuf, String)> = winfs::trail(&path)
            .into_iter()
            .map(|part| {
                let name = self.sidebar.name_of(&part).map_or_else(|| folder_label(&part), String::from);
                (part, name)
            })
            .collect();
        let builder = egui::UiBuilder::new().max_rect(inner).layout(Layout::left_to_right(Align::Center));
        ui.scope_builder(builder, |ui| {
            ScrollArea::horizontal()
                .id_salt("crumbs")
                .stick_to_right(true)
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.spacing_mut().button_padding = vec2(6.0, 4.0);
                    let sense = if first.is_some() { Sense::click() } else { Sense::hover() };
                    let (area, response) = ui.allocate_exact_size(vec2(28.0, 28.0), sense);
                    if first.is_some() && response.hovered() {
                        ui.painter().rect_filled(area, 6.0, theme::colors().raised);
                    }
                    icons::paint(ui, Rect::from_center_size(area.center(), vec2(19.0, 19.0)), icon, 1.0);
                    if let Some(first) = first {
                        let title = folder_label(&first);
                        response.widget_info(|| {
                            egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Go to {title}"))
                        });
                        if response.on_hover_text(title).clicked() {
                            actions.push(Action::Navigate(first));
                        }
                    }
                    let last = parts.len().saturating_sub(1);
                    for (i, (part, name)) in parts.into_iter().enumerate() {
                        let (area, _) = ui.allocate_exact_size(vec2(16.0, 28.0), Sense::hover());
                        glyphs::paint(ui, area.center(), 12.0, Glyph::ChevronRight, theme::WEAK);
                        let mut text = RichText::new(name).size(14.5);
                        if i == last {
                            text = text.family(theme::bold());
                        }
                        let crumb = egui::Button::new(text).frame_when_inactive(false).corner_radius(6.0);
                        if ui.add(crumb).clicked() {
                            actions.push(Action::Navigate(part));
                        }
                    }
                });
        });
        if bar.clicked() {
            self.edit_address();
        }
    }

    /// New, Cut, Copy and so on. What does not fit moves into "More".
    pub(crate) fn command_row(&mut self, ui: &mut Ui, can: Ability, actions: &mut Vec<Action>) {
        let row = ui.max_rect();
        let y = row.top() + BUTTON / 2.0;
        let tab = &self.tabs[self.active];
        let (grid, sequences, details) = (tab.grid, tab.params.group_sequences, self.settings.data.details);
        let kind = tab.params.kind;

        let right_tools = |text: bool| {
            let collection = Page::of(&self.tabs[self.active].path).is_some() || self.tabs[self.active].search.is_some();
            [
                Tool {
                    tip: "Show numbered images as one item".into(),
                    text,
                    enabled: can.files && !collection,
                    on: sequences,
                    ..Tool::new(Glyph::Sequence, "Sequences")
                },
                Tool { enabled: can.files, on: !grid, ..Tool::new(Glyph::List, "List") },
                Tool { enabled: can.files, on: grid, ..Tool::new(Glyph::Grid, "Grid") },
                Tool {
                    tip: "Show details of the selected item".into(),
                    text,
                    enabled: can.files,
                    on: details,
                    ..Tool::new(Glyph::Details, "Details")
                },
            ]
        };
        const BEFORE_DETAILS: f32 = 13.0;
        let right_width =
            |tools: &[Tool]| tools.iter().map(|t| t.width(ui) + 4.0).sum::<f32>() + BEFORE_DETAILS + MARGIN;

        let make = |slot: Slot| {
            let menu = |glyph, label| Tool { text: true, arrow: true, enabled: can.files, ..Tool::new(glyph, label) };
            match slot {
                Slot::New => Tool {
                    main: can.place,
                    enabled: can.place,
                    tip: "New folder or text document".into(),
                    ..menu(Glyph::New, "New")
                },
                Slot::Do(command) => Tool {
                    tip: command.tip(),
                    enabled: can.allows(command),
                    ..Tool::new(command.glyph(), command.label())
                },
                Slot::Sort => menu(Glyph::Sort, "Sort"),
                Slot::View => Tool { enabled: true, ..menu(Glyph::View, "View") },
                Slot::Filter => Tool { on: kind.is_some(), ..menu(Glyph::Filter, "Filter") },
                Slot::More | Slot::Line => Tool::new(Glyph::More, "More"),
            }
        };
        let width_of = |slot: Slot| if slot == Slot::Line { 17.0 } else { make(slot).width(ui) };

        let mut slots = vec![Slot::New, Slot::Line];
        slots.extend(
            [Command::Cut, Command::Copy, Command::Paste, Command::Rename, Command::Share, Command::Delete]
                .map(Slot::Do),
        );
        slots.extend([Slot::Line, Slot::Sort, Slot::View, Slot::Filter, Slot::Line]);
        let left_width = |slots: &[Slot]| MARGIN + slots.iter().map(|&s| width_of(s)).sum::<f32>() + width_of(Slot::More);

        let mut tools = right_tools(true);
        if left_width(&slots) + right_width(&tools) > row.width() {
            tools = right_tools(false);
        }
        let mut hidden = Vec::new();
        while left_width(&slots) + right_width(&tools) > row.width() && slots.len() > 1 {
            let slot = slots.pop().unwrap();
            if slot != Slot::Line {
                hidden.insert(0, slot);
            }
        }
        slots.push(Slot::More);

        let mut x = row.right() - right_width(&tools);
        let mut pressed = None;
        for (i, tool) in tools.into_iter().enumerate() {
            if i == 3 {
                vertical_line(ui, x + 4.0, y);
                x += BEFORE_DETAILS;
            }
            let rect = Rect::from_min_size(pos2(x, row.top()), vec2(tool.width(ui), BUTTON));
            x = rect.right() + 4.0;
            if tool.show(ui, rect).clicked() {
                pressed = Some(i);
            }
        }
        let env = self.env.clone();
        match pressed {
            Some(0) => {
                let tab = &mut self.tabs[self.active];
                tab.params.group_sequences = !sequences;
                tab.update_view(&env);
                self.settings.data.sequences = !sequences;
                env.change_defaults(|d| d.sequences = !sequences);
                self.settings.save();
            }
            Some(3) => {
                self.settings.data.details = !details;
                self.settings.save();
            }
            Some(i) => {
                self.tabs[self.active].grid = i == 2;
                self.tabs[self.active].scroll_to_cursor = true;
            }
            None => {}
        }

        let mut x = row.left() + MARGIN;
        for slot in slots {
            if slot == Slot::Line {
                vertical_line(ui, x + 8.0, y);
                x += 17.0;
                continue;
            }
            let tool = make(slot);
            let rect = Rect::from_min_size(pos2(x, row.top()), vec2(tool.width(ui), BUTTON));
            x = rect.right();
            let response = tool.show(ui, rect);
            if let Slot::Do(command) = slot {
                if response.clicked() {
                    actions.push(Action::Do(command));
                }
                continue;
            }
            let stays = matches!(slot, Slot::View | Slot::Sort | Slot::Filter);
            let close = if stays {
                egui::PopupCloseBehavior::CloseOnClickOutside
            } else {
                egui::PopupCloseBehavior::CloseOnClick
            };
            egui::Popup::menu(&response).gap(4.0).close_behavior(close).show(|ui| {
                menu::prepare(ui);
                self.slot_menu(ui, slot, &hidden, can, actions);
            });
        }
    }

    fn slot_menu(&mut self, ui: &mut Ui, slot: Slot, hidden: &[Slot], can: Ability, actions: &mut Vec<Action>) {
        match slot {
            Slot::New => {
                for command in [Command::NewFolder, Command::NewText] {
                    menu::command(ui, command, can, actions);
                }
            }
            Slot::Sort => self.sort_menu(ui),
            Slot::View => self.view_menu(ui),
            Slot::Filter => self.filter_menu(ui),
            Slot::More => {
                for &slot in hidden {
                    match slot {
                        Slot::Do(command) => menu::command(ui, command, can, actions),
                        Slot::Sort | Slot::View | Slot::Filter => {
                            let title = match slot {
                                Slot::Sort => "Sort",
                                Slot::View => "View",
                                _ => "Filter",
                            };
                            if slot != Slot::View && !can.files {
                                continue;
                            }
                            let config = egui::containers::menu::MenuConfig::new()
                                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
                            let button = egui::Button::new(RichText::new(title).size(14.0))
                                .min_size(vec2(0.0, 32.0));
                            // In line with the labels of the other entries.
                            ui.spacing_mut().button_padding.x = 38.0;
                            egui::containers::menu::SubMenuButton::from_button(button).config(config).ui(ui, |ui| {
                                menu::prepare(ui);
                                self.slot_menu(ui, slot, &[], can, actions);
                            });
                        }
                        _ => {}
                    }
                }
                if !hidden.is_empty() {
                    menu::divider(ui);
                }
                for command in [Command::Undo, Command::SelectAll] {
                    menu::command(ui, command, can, actions);
                }
                menu::divider(ui);
                for command in [Command::OpenWith, Command::CopyPath, Command::Terminal] {
                    menu::command(ui, command, can, actions);
                }
                menu::divider(ui);
                for command in [Command::DeleteForever, Command::Properties, Command::MoreOptions] {
                    menu::command(ui, command, can, actions);
                }
            }
            Slot::Do(_) | Slot::Line => {}
        }
    }

    fn sort_menu(&mut self, ui: &mut Ui) {
        let tab = &mut self.tabs[self.active];
        let before = (tab.params.sort, tab.params.descending);
        for sort in SortBy::ALL {
            if menu::check(ui, sort.label(), tab.params.sort == sort).clicked() {
                tab.params.sort = sort;
            }
        }
        menu::divider(ui);
        for (label, descending) in [("Ascending", false), ("Descending", true)] {
            if menu::check(ui, label, tab.params.descending == descending).clicked() {
                tab.params.descending = descending;
            }
        }
        if before != (tab.params.sort, tab.params.descending) {
            tab.update_view(&self.env);
        }
        if Page::of(&tab.path) == Some(Page::Home) {
            return;
        }
        menu::divider(ui);
        menu::caption(ui, "Group by");
        for group in GroupBy::ALL {
            if menu::check(ui, group.label(), tab.params.group == group).clicked() {
                tab.group_by(group, &self.env);
            }
        }
    }

    fn filter_menu(&mut self, ui: &mut Ui) {
        let tab = &mut self.tabs[self.active];
        let before = tab.params.kind;
        if menu::check(ui, "Everything", before.is_none()).clicked() {
            tab.params.kind = None;
        }
        menu::divider(ui);
        for kind in FileKind::ALL {
            if menu::check(ui, kind.label(), before == Some(kind)).clicked() {
                tab.params.kind = if before == Some(kind) { None } else { Some(kind) };
            }
        }
        if before != tab.params.kind {
            tab.update_view(&self.env);
        }
    }

    fn view_menu(&mut self, ui: &mut Ui) {
        let env = self.env.clone();
        let (mut save, mut resized) = (false, false);
        let settings = &mut self.settings.data;
        if menu::check(ui, "Sidebar", settings.sidebar).clicked() {
            settings.sidebar = !settings.sidebar;
            save = true;
        }
        if menu::check(ui, "Details pane", settings.details).clicked() {
            settings.details = !settings.details;
            save = true;
        }
        let followed = menu::check(ui, "Open sidebar to current folder", settings.follow).clicked();
        settings.follow ^= followed;
        menu::divider(ui);
        if menu::check(ui, "Yellow folders", settings.yellow_folders).clicked() {
            settings.yellow_folders = !settings.yellow_folders;
            icons::set_yellow_folders(ui.ctx(), settings.yellow_folders);
            save = true;
        }
        if menu::check(ui, "Black background (OLED)", settings.black).clicked() {
            settings.black = !settings.black;
            theme::set_black(ui.ctx(), settings.black);
            save = true;
        }
        if menu::check(ui, "Open photos in FastFiles", settings.open_photos).clicked() {
            settings.open_photos = !settings.open_photos;
            save = true;
        }
        menu::divider(ui);
        for (label, app_icons) in [("App icons", true), ("FastFiles icons", false)] {
            if menu::check(ui, label, settings.app_icons == app_icons).clicked() {
                settings.app_icons = app_icons;
                self.thumbs.app_icons = app_icons;
                save = true;
            }
        }
        menu::divider(ui);
        let tab = &mut self.tabs[self.active];
        if menu::check(ui, "Hidden files", tab.params.show_hidden).clicked() {
            tab.params.show_hidden = !tab.params.show_hidden;
            tab.update_view(&env);
            settings.show_hidden = tab.params.show_hidden;
            env.change_defaults(|d| d.show_hidden = settings.show_hidden);
            save = true;
        }
        menu::divider(ui);
        menu::caption(ui, "Thumbnail size");
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ui.spacing_mut().slider_width = menu::WIDTH - 30.0;
            let slider = egui::Slider::new(&mut settings.tile, 90.0..=260.0).show_value(false);
            resized = ui.add(slider).changed();
        });
        ui.add_space(6.0);
        if followed {
            self.reveal();
        }
        if save || followed {
            self.settings.save();
        } else if resized {
            self.settings.save_later();
        }
    }
}

/// The box of the address and of the search.
fn field(ui: &Ui, rect: Rect, focused: bool) {
    let line = if focused { theme::OUTLINE } else { theme::colors().raised };
    ui.painter().rect(rect, 8.0, theme::colors().field, Stroke::new(1.0, line), StrokeKind::Inside);
}

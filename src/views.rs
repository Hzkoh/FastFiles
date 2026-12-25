//! Drawing of the list, the grid and the details pane.
//!
//! List and grid only touch the rows inside the viewport, so a frame costs the
//! same for 50 files and for 50,000.

use std::collections::HashSet;

use eframe::egui::{
    self, Align, Align2, Color32, FontId, Id, Rect, Response, ScrollArea, Sense, Stroke, Ui,
    pos2, text::LayoutJob, text::TextWrapping, vec2,
};

use crate::app::Action;
use crate::folder::{Entry, Folder, ItemId, SortBy};
use crate::glyphs::{self, Glyph};
use crate::icons::{self, Icon};
use crate::menu::{self, Ability};
use crate::pages::QuickAccess;
use crate::tab::Tab;
use crate::theme;
use crate::thumbs::{self, IconOf, Key, Thumbs};
use crate::winfs::{self, format_time, path_key};
use crate::{app, drag, fileops};

const ROW: f32 = 26.0;
const HEADER: f32 = 28.0;
const GAP: f32 = 10.0;
const PAD: f32 = 12.0;
/// Height of a name in the grid.
const NAME: f32 = 36.0;

pub fn format_count(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 999.5 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if value < 10.0 { format!("{value:.1} {}", UNITS[unit]) } else { format!("{value:.0} {}", UNITS[unit]) }
}

fn type_label(folder: &Folder, id: ItemId) -> String {
    let entry = folder.entry(id);
    let ext = entry.ext().to_uppercase();
    match (entry.is_dir(), folder.sequence(id).is_some(), ext.is_empty()) {
        (true, ..) => "Folder".into(),
        (_, true, _) => format!("{ext} sequence"),
        (_, _, true) => "File".into(),
        _ => format!("{ext} file"),
    }
}

/// Which folder a file from somewhere else is in, as seen from the open one.
fn place_label(folder: &Folder, id: ItemId) -> String {
    let dir = folder.dir_of(folder.entry(id));
    match dir.strip_prefix(&folder.path) {
        Ok(below) if below.as_os_str().is_empty() => "This folder".into(),
        Ok(below) => below.to_string_lossy().into_owned(),
        Err(_) => crate::tab::folder_label(dir),
    }
}

/// "287 frames" and, when some are absent, "4 missing".
fn frame_labels(folder: &Folder, id: ItemId) -> Option<(String, Option<String>)> {
    let found = &folder.sequence(id)?.found;
    let missing = found.missing_count() as usize;
    Some((
        format!("{} frames", format_count(found.files.len())),
        (missing > 0).then(|| format!("{} missing", format_count(missing))),
    ))
}

pub fn text_right(ui: &Ui, right: f32, y: f32, text: &str, color: Color32) -> f32 {
    let font = FontId::proportional(12.5);
    ui.painter().text(pos2(right, y), Align2::RIGHT_CENTER, text, font, color).left()
}

/// Draws one line, cut off with "…" when it does not fit. Returns whether it was cut.
pub fn text_elided(ui: &Ui, left: f32, y: f32, width: f32, text: &str, size: f32, color: Color32) -> bool {
    let mut job =
        LayoutJob::simple_singleline(text.to_owned(), FontId::proportional(size), color);
    job.wrap = TextWrapping::truncate_at_width(width.max(0.0));
    let galley = ui.painter().layout_job(job);
    let cut = galley.elided;
    ui.painter().galley(pos2(left, y - galley.size().y / 2.0), galley, color);
    cut
}

/// What the items need to know about the rest of the app.
#[derive(Clone, Copy)]
pub struct Around<'a> {
    pub pinned: &'a HashSet<String>,
    /// Files that were cut are drawn fainter.
    pub cut: &'a HashSet<String>,
    /// Path keys of the favorites of FastFiles.
    pub favorites: &'a HashSet<String>,
    pub can: Ability,
    /// What is drawn above the items, on the Home page.
    pub top: Option<&'a QuickAccess<'a>>,
}

impl Around<'_> {
    fn is_cut(&self, tab: &Tab, id: ItemId) -> bool {
        !self.cut.is_empty() && self.cut.contains(&path_key(&tab.folder.open_path(id)))
    }
}

/// Mouse handling shared by list rows and grid tiles.
fn item_input(
    ui: &Ui,
    rect: Rect,
    tab: &mut Tab,
    id: ItemId,
    around: Around,
    actions: &mut Vec<Action>,
) -> Response {
    let response = ui.interact(rect, Id::unique(("item", tab.id, id)), Sense::click_and_drag());
    let entry = tab.folder.entry(id);
    let is_dir = entry.is_dir();
    response.widget_info(|| {
        let selected = tab.is_selected(id);
        egui::WidgetInfo::selected(egui::Role::Button, true, selected, &entry.name)
    });
    if response.clicked() {
        let modifiers = ui.input(|i| i.modifiers);
        if modifiers.shift {
            tab.select_to(id);
        } else if modifiers.command {
            tab.toggle(id);
        } else {
            tab.select_only(id);
        }
    }
    if response.secondary_clicked() && !tab.is_selected(id) {
        tab.select_only(id);
    }
    if response.double_clicked() {
        actions.push(Action::Open(id));
    }
    let moved = |i: &egui::InputState| {
        let (from, to) = (i.pointer.press_origin(), i.pointer.latest_pos());
        from.zip(to).is_some_and(|(from, to)| from.distance(to) > 6.0)
    };
    if response.dragged_by(egui::PointerButton::Primary) && ui.input(moved) && !around.can.fixed && !drag::is_dragging(ui.ctx()) {
        if !tab.is_selected(id) {
            tab.select_only(id);
        }
        actions.push(Action::DragOut);
    }
    if is_dir {
        drag::zone(&response, &tab.folder.open_path(id));
    }
    if response.middle_clicked() && is_dir {
        actions.push(Action::NewTab(tab.folder.open_path(id)));
    }
    response.context_menu(|ui| menu::for_items(ui, tab, id, around, actions));
    if tab.folder.is_collection() {
        // The same name can be in many folders.
        return response.on_hover_text(tab.folder.open_path(id).to_string_lossy());
    }
    response
}

struct Columns {
    name: (f32, f32),
    kind: Option<(f32, f32)>,
    size: (f32, f32),
    modified: Option<(f32, f32)>,
}

impl Columns {
    /// Narrow windows drop the less useful columns.
    fn new(left: f32, width: f32) -> Self {
        let mut right = left + width - 8.0;
        let mut take = |w: f32| {
            right -= w;
            (right, right + w)
        };
        let modified = (width > 460.0).then(|| take(140.0));
        let size = take(90.0);
        let kind = (width > 620.0).then(|| take(130.0));
        Self { name: (left, right), kind, size, modified }
    }
}

pub fn list(ui: &mut Ui, tab: &mut Tab, thumbs: &mut Thumbs, around: Around, actions: &mut Vec<Action>) {
    let bar = ui.spacing().scroll.allocated_width();
    let columns = Columns::new(ui.max_rect().left(), ui.available_width() - bar);
    if around.top.is_none() {
        header(ui, tab, &columns, actions);
    }
    ui.spacing_mut().item_spacing.y = 0.0;

    let mut area = ScrollArea::vertical()
        .id_salt((tab.id, &tab.path, "list"))
        .auto_shrink(false);
    if let Some(offset) = tab.force_scroll {
        area = area.vertical_scroll_offset(offset * tab.order.len() as f32 * ROW);
    }
    area.show_viewport(ui, |ui, view| {
        let (top, left) = (ui.max_rect().top(), ui.max_rect().left());
        let width = ui.available_width();
        let lines = Lines::new(tab, 1, ROW, 34.0, around.top.map_or(0.0, |t| t.height(width)));
        ui.set_height(lines.height);
        let row_rect = |i: usize| Rect::from_min_size(pos2(left, top + lines.place(i).0), vec2(width, ROW));
        background(ui, tab, around, actions);
        lines.draw_top(ui, view, Rect::from_min_size(pos2(left, top), vec2(width, 0.0)), around, actions);
        scroll_to_cursor(ui, tab, row_rect);

        tab.columns = 1;
        tab.page = ((view.height() / ROW) as usize).max(1);
        lines.headings(ui, tab, view, Rect::from_min_size(pos2(left, top), vec2(width, 0.0)), around, actions);
        let visible = lines.visible(view);
        for i in visible.iter().copied() {
            let id = tab.order[i];
            let rect = row_rect(i);
            let response = item_input(ui, rect, tab, id, around, actions);
            let state = (response.hovered(), around.is_cut(tab, id));
            list_row(ui, rect, tab, id, thumbs, &columns, state);
            if tab.rename.as_ref().is_some_and(|r| r.id == id) {
                let left = columns.name.0 + PAD + 20.0;
                let right = columns.name.1 - 4.0;
                rename_box(ui, Rect::from_x_y_ranges(left..=right, rect.y_range()), tab, actions);
            }
        }
        forget_rename(tab, visible);
    });
}

fn tile_background(ui: &Ui, rect: Rect, selected: bool, hovered: bool) {
    let (fill, line) = match (selected, hovered) {
        (true, _) => (theme::SELECTED, Stroke::new(1.0, theme::OUTLINE)),
        (_, true) => (theme::colors().hover, Stroke::NONE),
        _ => return,
    };
    ui.painter().rect(rect, 10.0, fill, line, egui::StrokeKind::Inside);
}

/// The field for a new name. Enter or a click elsewhere takes it, Escape does not.
fn rename_box(ui: &mut Ui, rect: Rect, tab: &mut Tab, actions: &mut Vec<Action>) {
    let Some(rename) = &mut tab.rename else { return };
    let id = Id::unique("rename");
    let line = if rename.problem.is_some() { theme::RED } else { theme::OUTLINE };
    ui.painter().rect(rect, 4.0, theme::colors().field, Stroke::new(1.0, line), egui::StrokeKind::Inside);
    let edit = egui::TextEdit::singleline(&mut rename.text)
        .id(id)
        .font(FontId::proportional(13.5))
        .align(egui::Align2::LEFT_CENTER)
        .frame(egui::Frame::NONE);
    let response = ui.put(rect.shrink2(vec2(6.0, 2.0)), edit);
    if std::mem::take(&mut rename.focus) {
        response.request_focus();
        // Without the extension, which usually stays the same.
        let name = &rename.text;
        let is_dir = tab.folder.entry(rename.id).is_dir();
        let stem = name.rfind('.').filter(|&dot| dot > 0 && !is_dir).unwrap_or(name.len());
        app::set_cursor(ui.ctx(), id, 0, name[..stem].chars().count());
        return;
    }
    if response.changed() {
        rename.problem = None;
    }
    if let Some(problem) = rename.problem {
        let painter = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Foreground, id));
        let galley = painter.layout_no_wrap(problem.into(), FontId::proportional(12.5), theme::TEXT);
        let area = Rect::from_min_size(rect.left_bottom() + vec2(0.0, 4.0), galley.size() + vec2(16.0, 10.0));
        painter.rect(area, 6.0, theme::colors().menu, Stroke::new(1.0, theme::RED), egui::StrokeKind::Inside);
        painter.galley(area.min + vec2(8.0, 5.0), galley, theme::TEXT);
    }
    if !response.lost_focus() {
        return;
    }
    let (escape, enter) = ui.input(|i| (i.key_pressed(egui::Key::Escape), i.key_pressed(egui::Key::Enter)));
    let name = rename.text.trim().to_owned();
    let same = name == tab.folder.entry(rename.id).name;
    let problem = fileops::name_problem(&name);
    if enter && !same && problem.is_some() {
        rename.problem = problem;
        response.request_focus();
        return;
    }
    let file = rename.file.clone();
    tab.rename = None;
    if !escape && !same && problem.is_none() {
        actions.push(Action::Rename(file, name));
    }
}

/// Scrolling the field out of sight ends it.
fn forget_rename(tab: &mut Tab, visible: impl IntoIterator<Item = usize>) {
    if let Some(rename) = &tab.rename
        && !rename.focus
        && !visible.into_iter().any(|i| tab.order[i] == rename.id)
    {
        tab.rename = None;
    }
}

/// The space next to the items. A click selects nothing, a right-click opens the
/// menu of the folder. Call before drawing the items, so that they are in front.
pub fn background(ui: &Ui, tab: &mut Tab, around: Around, actions: &mut Vec<Action>) {
    let response = ui.interact(ui.clip_rect(), Id::unique(("empty space", tab.id)), Sense::click());
    if response.clicked() || response.secondary_clicked() {
        tab.select_nothing();
    }
    if around.can.place {
        drag::zone(&response, &tab.path);
    }
    drag::scroll_at_edges(ui);
    response.context_menu(|ui| menu::for_folder(ui, around.can, actions));
}

fn scroll_to_cursor(ui: &Ui, tab: &mut Tab, rect_of: impl Fn(usize) -> Rect) {
    if std::mem::take(&mut tab.scroll_to_cursor)
        && let Some(cursor) = tab.cursor
        && let Some(i) = tab.order.iter().position(|&id| id == cursor)
    {
        ui.scroll_to_rect_animation(rect_of(i), None, egui::style::ScrollAnimation::none());
    }
}

/// What `Entry::date` means here.
fn date_label(tab: &Tab) -> &'static str {
    if tab.place == crate::tab::Place::Gallery { "Date" } else { SortBy::Modified.label() }
}

fn header(ui: &mut Ui, tab: &Tab, columns: &Columns, actions: &mut Vec<Action>) {
    let (rect, _) =
        ui.allocate_exact_size(vec2(ui.available_width(), HEADER), Sense::hover());
    let mut cell = |sort: SortBy, (left, right): (f32, f32), align_right: bool| {
        let cell = Rect::from_x_y_ranges(left..=right, rect.y_range());
        let response = ui.interact(cell, Id::unique(("header", sort.label())), Sense::click());
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Button, true, sort.label())
        });
        let active = tab.params.sort == sort;
        let color = if active || response.hovered() { theme::TEXT } else { theme::WEAK };
        let arrow = match (active, tab.params.descending) {
            (false, _) => "",
            (_, false) => " ▲",
            (_, true) => " ▼",
        };
        let (x, align) = if align_right {
            (right - 10.0, Align2::RIGHT_CENTER)
        } else {
            (left + PAD, Align2::LEFT_CENTER)
        };
        let label = if sort == SortBy::Modified { date_label(tab) } else { sort.label() };
        let text = format!("{label}{arrow}");
        let font = FontId::proportional(12.5);
        ui.painter().text(pos2(x, rect.center().y), align, text, font, color);
        if response.clicked() {
            actions.push(Action::Sort(sort));
        }
    };
    cell(SortBy::Name, columns.name, false);
    if let Some(kind) = columns.kind.filter(|_| !tab.folder.is_collection()) {
        cell(SortBy::Type, kind, false);
    }
    cell(SortBy::Size, columns.size, true);
    if let Some(modified) = columns.modified {
        cell(SortBy::Modified, modified, false);
    }
    if let Some((left, _)) = columns.kind.filter(|_| tab.folder.is_collection()) {
        let at = pos2(left + PAD, rect.center().y);
        ui.painter().text(at, Align2::LEFT_CENTER, "Folder", FontId::proportional(12.5), theme::WEAK);
    }
    ui.painter().hline(rect.x_range(), rect.bottom(), Stroke::new(1.0, theme::colors().line));
}

fn list_row(
    ui: &Ui,
    rect: Rect,
    tab: &Tab,
    id: ItemId,
    thumbs: &mut Thumbs,
    columns: &Columns,
    (hovered, faint): (bool, bool),
) {
    let folder = &tab.folder;
    let entry = folder.entry(id);
    theme::row_background(ui, rect.shrink2(vec2(4.0, 1.0)), tab.is_selected(id), hovered);
    let y = rect.center().y;
    let left = columns.name.0 + PAD;
    icon(ui, Rect::from_center_size(pos2(left + 8.0, y), vec2(18.0, 18.0)), folder, id, thumbs, faint);

    let mut right = columns.name.1 - 10.0;
    if let Some((frames, missing)) = frame_labels(folder, id) {
        right = text_right(ui, right, y, &frames, theme::WEAK) - 10.0;
        if let Some(missing) = missing {
            right = text_right(ui, right, y, &missing, theme::WARN) - 10.0;
        }
    }
    if icons::is_blend_backup(entry.ext()) {
        right = text_right(ui, right, y, "backup", theme::WEAK) - 10.0;
    }
    let color = match (faint, entry.is_hidden()) {
        (true, _) => theme::TEXT.gamma_multiply(0.5),
        (_, true) => theme::WEAK,
        _ => theme::TEXT,
    };
    text_elided(ui, left + 26.0, y, right - left - 26.0, &entry.name, 13.5, color);

    if let Some((left, right)) = columns.kind {
        let text = if folder.is_collection() { place_label(folder, id) } else { type_label(folder, id) };
        text_elided(ui, left + PAD, y, right - left - PAD, &text, 12.5, theme::WEAK);
    }
    if !entry.is_dir() {
        text_right(ui, columns.size.1 - 10.0, y, &format_size(entry.size), theme::WEAK);
    }
    if let Some((left, right)) = columns.modified {
        let text = format_time(entry.date);
        text_elided(ui, left + PAD, y, right - left - PAD, &text, 12.5, theme::WEAK);
    }
}

/// Which icon of Windows a file gets, if any.
fn icon_of(folder: &Folder, id: ItemId) -> Option<IconOf> {
    let entry = folder.entry(id);
    if entry.is_dir() || folder.sequence(id).is_some() {
        return None;
    }
    match entry.ext() {
        "zip" | "rar" | "7z" => None,
        // Reading the icon out of a file must not download it.
        "exe" | "lnk" | "ico" | "url" | "scr" | "cur" | "ani" if !entry.is_cloud_only() => {
            Some(IconOf::File(folder.path_of(entry), entry.modified))
        }
        ext if icons::is_blend_backup(ext) => Some(IconOf::Type("blend".into())),
        // What follows the last dot is not always a type.
        ext if ext.len() > 16 || ext.contains(' ') || ext.bytes().all(|b| b.is_ascii_digit()) => None,
        ext => Some(IconOf::Type(ext.into())),
    }
}

/// The icon of Windows, or that of FastFiles until it is there or if there is none.
pub fn icon(ui: &Ui, rect: Rect, folder: &Folder, id: ItemId, thumbs: &mut Thumbs, faint: bool) {
    let entry = folder.entry(id);
    let opacity = if entry.is_hidden() || faint { 0.5 } else { 1.0 };
    if thumbs.app_icons
        && let Some(of) = icon_of(folder, id)
    {
        // They fill their square, ours have some space around them.
        let square = if rect.width() > 40.0 { rect.scale_from_center(0.88) } else { rect };
        let (square, pixels) = icons::pixel_square(ui, square);
        if let Some(texture) = thumbs.icon(of, pixels.min(256)) {
            // Old icons are small. Enlarge them only a little.
            let largest = texture.resolution_vec2() * 1.5 / ui.ctx().pixels_per_point();
            let place = if largest.x < square.width() { Rect::from_center_size(square.center(), largest) } else { square };
            ui.painter().image(texture.id(), place, icons::WHOLE, Color32::WHITE.gamma_multiply(opacity));
            return;
        }
    }
    let icon = if !entry.is_dir() {
        icons::file(entry.ext(), folder.sequence(id).is_some())
    } else if winfs::server_of(&folder.path).is_some() && !winfs::is_wsl(&folder.path) {
        Icon::FolderNetwork
    } else {
        icons::folder(ui, &folder.path_of(entry))
    };
    if icon == Icon::Folder
        && rect.width() > 40.0
        && let Some(photo) = thumbs.get(Key::Inside(folder.path_of(entry), entry.modified))
    {
        return icons::paint_folder(ui, rect, &photo, opacity);
    }
    icons::paint(ui, rect, icon, opacity);
}

fn wants_thumbnail(entry: &Entry, app_icons: bool) -> bool {
    !entry.is_dir()
        && !entry.is_cloud_only()
        && thumbs::is_supported(entry.ext())
        && !(app_icons && entry.ext() == "ico")
}

/// The thumbnail, if there is one and it is ready.
pub fn thumbnail(folder: &Folder, id: ItemId, thumbs: &mut Thumbs) -> Option<egui::TextureHandle> {
    let file = folder.thumbnail_file(id);
    let key = wants_thumbnail(file, thumbs.app_icons).then(|| Key::Picture(folder.path_of(file), file.modified));
    thumbs.get(key?)
}

/// The thumbnail, or an icon until it is ready. It sits on the bottom edge, next
/// to the name below it, however wide or tall the image is.
fn picture(ui: &Ui, rect: Rect, folder: &Folder, id: ItemId, thumbs: &mut Thumbs, faint: bool) {
    let file = folder.thumbnail_file(id);
    let Some(texture) = thumbnail(folder, id, thumbs) else {
        let side = rect.width().min(rect.height());
        // The drawings have some empty space at the bottom themselves.
        let center = pos2(rect.center().x, rect.bottom() - side * 0.44);
        icon(ui, Rect::from_center_size(center, vec2(side, side)), folder, id, thumbs, faint);
        if icons::is_blend_backup(file.ext()) {
            badge(ui, rect.center_bottom(), Align2::CENTER_BOTTOM, "backup", theme::TEXT);
        }
        return;
    };
    let size = texture.resolution_vec2();
    let mut scale = (rect.width() / size.x).min(rect.height() / size.y);
    if size.max_elem() < 256.0 && file.ext() != "blend" {
        // The image itself is this small. Do not blow it up.
        scale = scale.min(1.0);
    }
    let size = size * scale;
    let area = Rect::from_min_size(pos2(rect.center().x - size.x / 2.0, rect.bottom() - size.y), size);
    let tint = Color32::WHITE.gamma_multiply(if faint { 0.5 } else { 1.0 });
    ui.painter().image(texture.id(), area, icons::WHOLE, tint);
    if file.ext() == "blend" {
        // Without the logo it would look like a normal picture.
        let logo = Rect::from_min_size(area.right_bottom() - vec2(24.0, 24.0), vec2(20.0, 20.0));
        ui.painter().rect_filled(logo.expand(2.0), 5.0, Color32::from_black_alpha(150));
        icon(ui, logo, folder, id, thumbs, faint);
    }
}

/// Lines of items below one heading. Without groups there is one without a heading.
struct Section {
    /// Items `start..end`.
    start: usize,
    end: usize,
    /// Of the heading, and of the first line below it.
    top: f32,
    lines_top: f32,
}

/// Where everything is, for the list and for the grid.
struct Lines {
    sections: Vec<Section>,
    columns: usize,
    /// Height of one line.
    line: f32,
    height: f32,
}

impl Lines {
    /// The first line is `top` below the start.
    fn new(tab: &Tab, columns: usize, line: f32, heading: f32, top: f32) -> Self {
        let (starts, heading) = match tab.groups.is_empty() {
            true => (vec![0], 0.0),
            false => (tab.groups.iter().map(|g| g.start).collect(), heading),
        };
        let mut height = top;
        let sections = (0..starts.len())
            .map(|i| {
                let (start, end) = (starts[i], starts.get(i + 1).copied().unwrap_or(tab.order.len()));
                let section = Section { start, end, top: height, lines_top: height + heading };
                height = section.lines_top + (end - start).div_ceil(columns) as f32 * line;
                section
            })
            .collect();
        Self { sections, columns, line, height }
    }

    /// The top of an item, and its column.
    fn place(&self, i: usize) -> (f32, usize) {
        let section = &self.sections[self.sections.partition_point(|s| s.start <= i).max(1) - 1];
        let i = i - section.start;
        (section.lines_top + (i / self.columns) as f32 * self.line, i % self.columns)
    }

    fn visible(&self, view: Rect) -> Vec<usize> {
        let mut visible = Vec::new();
        for section in &self.sections {
            let line_at = |y: f32| ((y - section.lines_top) / self.line).max(0.0);
            let last = (section.start + line_at(view.bottom()).ceil() as usize * self.columns).min(section.end);
            let first = (section.start + line_at(view.top()) as usize * self.columns).min(last);
            visible.extend(first..last);
        }
        visible
    }

    /// Draws what is above the first line.
    fn draw_top(&self, ui: &mut Ui, view: Rect, area: Rect, around: Around, actions: &mut Vec<Action>) {
        if let Some(top) = around.top {
            let height = self.sections.first().map_or(0.0, |s| s.top);
            if view.top() < height {
                top.draw(ui, area.with_max_y(area.top() + height), actions);
            }
        }
    }

    /// Draws the headings. A click opens or closes the group.
    fn headings(&self, ui: &Ui, tab: &Tab, view: Rect, area: Rect, around: Around, actions: &mut Vec<Action>) {
        for (section, group) in self.sections.iter().zip(&tab.groups) {
            if section.top >= view.bottom() || section.lines_top <= view.top() {
                continue;
            }
            let rect = area.with_min_y(area.top() + section.top).with_max_y(area.top() + section.lines_top);
            let rect = rect.shrink2(vec2(4.0, 3.0));
            let response = ui.interact(rect, Id::unique(("heading", tab.id, group.key)), Sense::click());
            response.widget_info(|| {
                egui::WidgetInfo::selected(egui::Role::CheckBox, true, group.open, &group.title)
            });
            if response.hovered() {
                ui.painter().rect_filled(rect, 6.0, theme::colors().hover);
            }
            let y = rect.center().y;
            let arrow = if group.open { Glyph::ChevronDown } else { Glyph::ChevronRight };
            glyphs::paint(ui, pos2(rect.left() + 14.0, y), 12.0, arrow, theme::WEAK);
            let font = FontId::proportional(14.5);
            let at = pos2(rect.left() + 28.0, y);
            let title = ui.painter().text(at, Align2::LEFT_CENTER, &group.title, font, theme::TEXT);
            let at = pos2(title.right() + 10.0, y);
            let font = FontId::proportional(12.5);
            ui.painter().text(at, Align2::LEFT_CENTER, format_count(group.count), font, theme::WEAK);
            if response.clicked() {
                actions.push(Action::ToggleGroup(group.key));
            }
            response.context_menu(|ui| menu::for_folder(ui, around.can, actions));
        }
    }
}

pub fn grid(
    ui: &mut Ui,
    tab: &mut Tab,
    thumbs: &mut Thumbs,
    tile: f32,
    around: Around,
    actions: &mut Vec<Action>,
) {
    let picture_height = (tile * 0.66).round();
    // Room for two lines of text.
    let cell = vec2(tile + GAP, picture_height + NAME + 6.0);
    ui.add_space(6.0);
    let mut area = ScrollArea::vertical()
        .id_salt((tab.id, &tab.path, "grid"))
        .auto_shrink(false);
    if let Some(offset) = tab.force_scroll {
        let rows = tab.order.len().div_ceil(tab.columns);
        area = area.vertical_scroll_offset(offset * rows as f32 * cell.y);
    }
    area.show_viewport(ui, |ui, view| {
        let (top, left) = (ui.max_rect().top(), ui.max_rect().left() + GAP);
        let columns = (((ui.available_width() - GAP) / cell.x) as usize).max(1);
        let lines = Lines::new(tab, columns, cell.y, 40.0, around.top.map_or(0.0, |t| t.height(ui.available_width())));
        ui.set_height(lines.height);
        let tile_rect = |i: usize| {
            let (y, column) = lines.place(i);
            Rect::from_min_size(pos2(left + column as f32 * cell.x, top + y), cell - vec2(GAP, 2.0))
        };
        background(ui, tab, around, actions);
        let area = Rect::from_min_size(ui.max_rect().min, vec2(ui.available_width(), 0.0));
        lines.draw_top(ui, view, area, around, actions);
        scroll_to_cursor(ui, tab, tile_rect);

        tab.columns = columns;
        tab.page = ((view.height() / cell.y) as usize).max(1) * columns;
        lines.headings(ui, tab, view, area, around, actions);
        let visible = lines.visible(view);
        for i in visible.iter().copied() {
            let id = tab.order[i];
            let rect = tile_rect(i);
            let response = item_input(ui, rect, tab, id, around, actions);
            let faint = around.is_cut(tab, id);
            tile_background(ui, rect, tab.is_selected(id), response.hovered());
            let image = Rect::from_min_size(rect.min, vec2(tile, picture_height));
            let image = image.shrink2(vec2(6.0, 0.0)).with_min_y(rect.top() + 6.0);
            picture(ui, image, &tab.folder, id, thumbs, faint);
            if let Some((frames, missing)) = frame_labels(&tab.folder, id) {
                badge(ui, image.left_bottom(), Align2::LEFT_BOTTOM, &frames, theme::TEXT);
                if let Some(missing) = missing {
                    badge(ui, image.left_top(), Align2::LEFT_TOP, &missing, theme::WARN);
                }
            }

            if tab.rename.as_ref().is_some_and(|r| r.id == id) {
                let name = rect.with_min_y(rect.top() + picture_height + 1.0);
                rename_box(ui, name.with_max_y(name.top() + 28.0).shrink2(vec2(3.0, 0.0)), tab, actions);
                continue;
            }
            let color = if faint { theme::TEXT.gamma_multiply(0.5) } else { theme::TEXT };
            let mut job = LayoutJob::simple(
                tab.folder.entry(id).name.clone(),
                FontId::proportional(12.5),
                color,
                tile - 10.0,
            );
            job.wrap.max_rows = 2;
            job.halign = Align::Center;
            let galley = ui.painter().layout_job(job);
            let at = pos2(rect.center().x, rect.top() + picture_height + 3.0);
            ui.painter().galley(at, galley, color);
        }
        forget_rename(tab, visible);
    });
}

fn badge(ui: &Ui, at: egui::Pos2, anchor: Align2, text: &str, color: Color32) {
    let galley =
        ui.painter().layout_no_wrap(text.to_owned(), FontId::proportional(11.0), color);
    let rect = anchor.anchor_size(at, galley.size() + vec2(10.0, 4.0));
    ui.painter().rect_filled(rect, 4.0, Color32::from_black_alpha(190));
    ui.painter().galley(rect.min + vec2(5.0, 2.0), galley, color);
}

pub fn details(ui: &mut Ui, tab: &Tab, thumbs: &mut Thumbs) {
    let Some(id) = tab.single() else {
        ui.add_space(24.0);
        ui.vertical_centered(|ui| match tab.selected_count() {
            0 => ui.weak("Select an item to see its details"),
            n => {
                ui.strong(format!("{} items selected", format_count(n)));
                ui.weak(format_size(tab.selected_size()))
            }
        });
        return;
    };
    let folder = &tab.folder;
    let entry = folder.entry(id);
    ui.add_space(8.0);
    let (rect, _) = ui.allocate_exact_size(
        vec2(ui.available_width(), (ui.available_width() * 0.7).min(260.0)),
        Sense::hover(),
    );
    picture(ui, rect, folder, id, thumbs, false);
    ui.add_space(8.0);
    ui.add(egui::Label::new(egui::RichText::new(&entry.name).size(15.0).strong()).wrap());
    ui.add_space(4.0);

    egui::Grid::new("facts").num_columns(2).spacing(vec2(14.0, 4.0)).show(ui, |ui| {
        let mut fact = |name: &str, value: String| {
            ui.weak(name);
            ui.label(value);
            ui.end_row();
        };
        fact("Type", type_label(folder, id));
        if !entry.is_dir() {
            fact("Size", format_size(entry.size));
        }
        fact("Modified", format_time(entry.modified));
        if entry.date != entry.modified && entry.date != 0 {
            let name = if tab.place == crate::tab::Place::Gallery { "Taken" } else { "Opened" };
            fact(name, format_time(entry.date));
        }
        if folder.dir_of(entry) != folder.path {
            fact("Folder", crate::tab::folder_label(folder.dir_of(entry)));
        }
        if let Some(sequence) = folder.sequence(id) {
            let found = &sequence.found;
            fact("Frames", format_count(found.files.len()));
            fact("Range", found.format_range((found.first, found.last)));
        }
        if entry.is_cloud_only() {
            fact("Status", "Online only".into());
        }
    });

    let Some(sequence) = folder.sequence(id) else { return };
    let found = &sequence.found;
    ui.add_space(8.0);
    ui.separator();
    if found.missing.is_empty() {
        ui.weak("No missing frames");
        return;
    }
    ui.horizontal(|ui| {
        let count = format_count(found.missing_count() as usize);
        ui.colored_label(theme::WARN, format!("Missing frames: {count}"));
        if ui.small_button("Copy").clicked() {
            ui.ctx().copy_text(found.missing_text());
        }
    });
    let height = ui.text_style_height(&egui::TextStyle::Monospace);
    ScrollArea::vertical().id_salt(("missing", &tab.path, id)).auto_shrink(false).show_rows(
        ui,
        height,
        found.missing.len(),
        |ui, rows| {
            for &range in &found.missing[rows] {
                ui.monospace(found.format_range(range));
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        assert_eq!(format_count(7), "7");
        assert_eq!(format_count(50_000), "50,000");
        assert_eq!(format_count(1_234_567), "1,234,567");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_size(1024 * 1024), "1.0 MB");
        assert_eq!(format_size(250 * 1024 * 1024), "250 MB");
    }
}

//! The large preview that Space opens: photos, text, and image sequences that play.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align2, Color32, ColorImage, FontId, Id, ImageData, Mesh, Pos2, Rect, RichText, ScrollArea, Sense, Shape,
    TextureHandle, TextureId, TextureOptions, Ui, Vec2, epaint::Vertex, pos2, vec2,
};

use crate::folder::{Folder, ItemId};
use crate::glyphs::{self, Glyph};
use crate::menu::{self, Command};
use crate::places::Com;
use crate::thumbs::{self, Thumbs};
use crate::{icons, theme, views, winfs};

/// Decoded frames may use this much memory.
const BUDGET: usize = 512 << 20;
/// Frames of a sequence are not decoded larger than this, so that they play.
const FRAME_SIDE: u32 = 1920;
/// Larger pictures are made smaller, even when zoomed in.
const LARGEST_SIDE: u32 = 16_384;
/// This much of a text file is shown.
const TEXT_BYTES: u64 = 64 << 10;
/// Name of the area that shows the picture.
const PICTURE: &str = "picture";
pub const SPEEDS: [u32; 6] = [12, 24, 25, 30, 50, 60];

enum Loaded {
    /// With the size of the file's picture, if that is known.
    Picture(Arc<ColorImage>, Option<(u32, u32)>),
    Text(String),
    Nothing,
}

#[derive(Default)]
struct Work {
    /// The most urgent one is the last.
    wanted: Vec<usize>,
    busy: HashSet<usize>,
    done: Vec<(usize, Loaded)>,
    quit: bool,
}

type Shared = Arc<(Mutex<Work>, Condvar)>;

struct Frame {
    path: PathBuf,
    size: u64,
    /// Reading it would download it.
    online: bool,
}

/// What is shown, so that a changed file is loaded again.
#[derive(PartialEq)]
struct Shown {
    file: PathBuf,
    modified: u64,
    size: u64,
}

/// A part of the picture: where it is in the picture, and in its image, from 0 to 1.
struct Piece<T> {
    place: Rect,
    inside: Rect,
    image: T,
}

/// The whole picture, once someone zooms into one that was made smaller. In pieces,
/// so that no single frame has to send all of it to the graphics card.
struct Detail {
    at: usize,
    found: Arc<Mutex<Option<Vec<Piece<ColorImage>>>>>,
    waiting: Vec<Piece<ColorImage>>,
    ready: Vec<Piece<TextureHandle>>,
}

/// How the picture is looked at. This never changes the file.
#[derive(Clone, Copy)]
struct Look {
    /// 1 is as large as the window.
    zoom: f32,
    /// From the middle of the window to the middle of the picture.
    offset: Vec2,
    /// Quarter turns to the right.
    turns: u8,
}

const WHOLE_LOOK: Look = Look { zoom: 1.0, offset: Vec2::ZERO, turns: 0 };

pub struct Preview {
    look: Look,
    /// The photo that `look` belongs to.
    look_at: usize,
    detail: Option<Detail>,
    /// Zoom at which one pixel of the picture is one pixel of the screen.
    real: f32,
    /// Width and height of the picture in the file.
    full_size: Option<(u32, u32)>,
    /// Start with this photo of a sequence.
    pub start: Option<PathBuf>,
    shown: Option<Shown>,
    /// One for each frame. `None`: this frame is missing.
    frames: Arc<Vec<Option<Frame>>>,
    /// These are numbered photos to look at one by one, not something that plays.
    photos: bool,
    /// Start with the last photo, because the user goes backwards.
    pub backwards: bool,
    /// Number of the first frame, and how many digits are written.
    first: u32,
    pad: usize,
    shared: Shared,
    loaded: HashMap<usize, Loaded>,
    bytes: usize,
    side: u32,
    at: usize,
    pub playing: bool,
    due: Instant,
    texture: Option<TextureHandle>,
    in_texture: Option<usize>,
    pub full_screen: bool,
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Preview {
    pub fn new() -> Self {
        Self {
            look: WHOLE_LOOK,
            look_at: 0,
            detail: None,
            real: 1.0,
            full_size: None,
            start: None,
            shown: None,
            frames: Arc::default(),
            photos: false,
            backwards: false,
            first: 0,
            pad: 0,
            shared: Shared::default(),
            loaded: HashMap::new(),
            bytes: 0,
            side: 0,
            at: 0,
            playing: false,
            due: Instant::now(),
            texture: None,
            in_texture: None,
            full_screen: false,
        }
    }

    /// The threads end on their own. One that waits for a slow disk is left alone.
    fn stop(&mut self) {
        let mut work = self.shared.0.lock().unwrap();
        work.quit = true;
        work.wanted.clear();
        drop(work);
        self.shared.1.notify_all();
    }

    /// Shows this item from now on. Quick if it already does. `side` is the size of
    /// the screen in pixels.
    pub fn show_item(&mut self, ctx: &egui::Context, folder: &Folder, id: ItemId, side: u32) {
        let entry = folder.entry(id);
        let file = folder.open_path(id);
        let now = Shown { file, modified: entry.modified, size: entry.size };
        if self.shown.as_ref() == Some(&now) {
            return;
        }
        // While a sequence is still being rendered it only gets longer.
        let same = self.shown.as_ref().is_some_and(|before| before.file == now.file);
        self.stop();
        self.shared = Shared::default();
        self.loaded.clear();
        (self.bytes, self.in_texture) = (0, None);
        (self.detail, self.full_size) = (None, None);
        (self.first, self.pad, self.frames) = match folder.sequence(id) {
            Some(sequence) => {
                let found = &sequence.found;
                self.photos = found.is_photos();
                let frames = folder.frames(id).into_iter().map(|entry| Frame {
                    path: folder.path_of(entry),
                    size: entry.size,
                    online: entry.is_cloud_only(),
                });
                match self.photos {
                    // A deleted photo is not missed.
                    true => (1, 1, Arc::new(frames.map(Some).collect())),
                    false => {
                        let slots = with_gaps(frames.collect(), found.first, found.last, &found.missing);
                        (found.first, found.pad, Arc::new(slots))
                    }
                }
            }
            // Reading a file that is only online would download it.
            None if entry.is_dir() || entry.is_cloud_only() => Default::default(),
            None => {
                let frame = Frame { path: now.file.clone(), size: entry.size, online: false };
                (0, 0, Arc::new(vec![Some(frame)]))
            }
        };
        let several = self.frames.len() > 1;
        self.photos &= several;
        for (i, frame) in self.frames.iter().enumerate() {
            if frame.as_ref().is_some_and(|frame| frame.online) {
                self.loaded.insert(i, Loaded::Nothing);
            }
        }
        if !same {
            self.playing = several && !self.photos;
            self.at = if self.photos && self.backwards { self.frames.len() - 1 } else { 0 };
            self.look = WHOLE_LOOK;
        }
        if let Some(start) = self.start.take().filter(|_| several) {
            let wanted = winfs::path_key(&start);
            let is_it = |frame: &Option<Frame>| frame.as_ref().is_some_and(|f| winfs::path_key(&f.path) == wanted);
            if let Some(at) = self.frames.iter().position(is_it) {
                (self.at, self.playing) = (at, false);
            }
        }
        self.look_at = self.at;
        self.at = self.at.min(self.frames.len().saturating_sub(1));
        self.due = Instant::now();
        self.side = if several && !self.photos { side.min(FRAME_SIDE) } else { side };
        self.shown = Some(now);
        let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
        let threads = if several { (cores / 2).clamp(2, 8) } else { self.frames.len() };
        for _ in 0..threads {
            let (shared, frames, side, ctx) = (self.shared.clone(), self.frames.clone(), self.side, ctx.clone());
            let measure = self.photos || !several;
            std::thread::spawn(move || worker(&shared, &frames, side, measure, &ctx));
        }
    }

    pub fn is_sequence(&self) -> bool {
        self.frames.len() > 1
    }

    /// Goes to the next or previous picture of a sequence. Returns false if there is
    /// none, so that it is the turn of the next file.
    pub fn step(&mut self, by: isize) -> bool {
        let to = self.at.checked_add_signed(by).filter(|&to| to < self.frames.len());
        if let Some(to) = to {
            self.playing = false;
            self.at = to;
        }
        to.is_some()
    }

    /// Around the middle of the window.
    pub fn zoom_by(&mut self, factor: f32) {
        self.zoom_to(self.look.zoom * factor, Vec2::ZERO);
    }

    /// The point `fixed`, seen from the middle of the window, stays where it is.
    fn zoom_to(&mut self, zoom: f32, fixed: Vec2) {
        // Up to 16 pixels of the screen for each one of the picture.
        let zoom = zoom.clamp(1.0, (self.real * 16.0).max(1.0));
        self.look.offset = fixed + (self.look.offset - fixed) * (zoom / self.look.zoom);
        self.look.zoom = zoom;
    }

    pub fn fit(&mut self) {
        (self.look.zoom, self.look.offset) = (1.0, Vec2::ZERO);
    }

    pub fn real_size(&mut self) {
        self.zoom_to(self.real, Vec2::ZERO);
    }

    pub fn rotate(&mut self) {
        self.look = Look { turns: (self.look.turns + 1) % 4, ..WHOLE_LOOK };
    }

    #[cfg(test)]
    pub fn view(&self) -> (f32, Vec2, u8, usize) {
        let pieces = self.detail.as_ref().map_or(0, |detail| detail.ready.len());
        (self.look.zoom, self.look.offset, self.look.turns, pieces)
    }

    /// Draws the picture and lets the mouse zoom and move it.
    fn draw_picture(&mut self, ui: &mut Ui, area: Rect, missing: bool) -> bool {
        let ctx = ui.ctx().clone();
        let Some(texture) = self.picture(&ctx) else { return false };
        let (texture, size) = (texture.id(), texture.resolution_vec2());
        if let Some(Loaded::Picture(_, full)) = self.loaded.get(&self.at) {
            self.full_size = full.or(self.full_size);
        }
        // Phones store photos lying down, together with how to turn them.
        let full = self.full_size.map(|(w, h)| vec2(w as f32, h as f32));
        let full = full.map(|f| if (f.x > f.y) == (size.x > size.y) { f } else { vec2(f.y, f.x) });
        let shrunk = full.map_or(size.max_elem() >= self.side as f32, |full| full.max_elem() > size.max_elem() + 1.0);
        let full = full.unwrap_or(size) / ctx.pixels_per_point();
        let turned = if self.look.turns % 2 == 1 { vec2(full.y, full.x) } else { full };
        let fit = (area.width() / turned.x).min(area.height() / turned.y);
        // Small pictures are not blown up.
        let fit = if shrunk { fit } else { fit.min(1.0) };
        self.real = 1.0 / fit;

        // Below the buttons, which are drawn later.
        let response = ui.interact(area, Id::unique(PICTURE), Sense::click_and_drag());
        let pointer = ctx.input(|i| i.pointer.latest_pos()).filter(|_| response.contains_pointer());
        if let Some(pointer) = pointer {
            let wheel = ctx.input(|i| i.smooth_scroll_delta.y / 240.0 + i.zoom_delta().ln());
            if wheel != 0.0 {
                self.zoom_to(self.look.zoom * wheel.exp(), pointer - area.center());
            }
            if response.double_clicked() {
                // Small ones have nothing more to show at their real size.
                let close = if self.real > 1.05 { self.real } else { 2.0 };
                let zoom = if self.look.zoom > 1.01 { 1.0 } else { close };
                self.zoom_to(zoom, pointer - area.center());
            }
        }
        if response.dragged_by(egui::PointerButton::Primary) {
            self.look.offset += response.drag_delta();
        }
        let drawn = full * fit * self.look.zoom;
        let seen = turned * fit * self.look.zoom;
        // No further than to the edge of the picture.
        let room = ((seen - area.size()) / 2.0).max(Vec2::ZERO);
        self.look.offset = self.look.offset.clamp(-room, room);
        if room != Vec2::ZERO && response.hovered() {
            let hand = if response.dragged() { egui::CursorIcon::Grabbing } else { egui::CursorIcon::Grab };
            ctx.set_cursor_icon(hand);
        }

        let middle = area.center() + self.look.offset;
        let turns = self.look.turns;
        let painter = ui.painter().with_clip_rect(area);
        let paint = |texture: TextureId, place: Rect, inside: Rect| {
            let mut mesh = Mesh::with_texture(texture);
            let tint = if missing { Color32::from_gray(70) } else { Color32::WHITE };
            let corners = |r: Rect| [r.left_top(), r.right_top(), r.right_bottom(), r.left_bottom()];
            for (at, uv) in corners(place).into_iter().zip(corners(inside)) {
                let mut way = (at - pos2(0.5, 0.5)) * drawn;
                for _ in 0..turns {
                    way = vec2(-way.y, way.x);
                }
                mesh.vertices.push(Vertex { pos: middle + way, uv, color: tint });
            }
            mesh.add_triangle(0, 1, 2);
            mesh.add_triangle(0, 2, 3);
            painter.add(Shape::mesh(mesh));
        };
        paint(texture, icons::WHOLE, icons::WHOLE);

        let larger = drawn.max_elem() * ctx.pixels_per_point() > size.max_elem() + 1.0;
        if shrunk && larger && !self.playing {
            for piece in self.sharp_pieces(&ctx) {
                paint(piece.image.id(), piece.place, piece.inside);
            }
        }
        true
    }

    /// The parts of the whole picture that are ready. Starts to load it if necessary.
    fn sharp_pieces(&mut self, ctx: &egui::Context) -> &[Piece<TextureHandle>] {
        if self.detail.as_ref().is_none_or(|detail| detail.at != self.at) {
            let found = Arc::new(Mutex::new(None));
            self.detail = Some(Detail { at: self.at, found: found.clone(), waiting: Vec::new(), ready: Vec::new() });
            let file = self.frames[self.at].as_ref().filter(|frame| !frame.online).map(|frame| frame.path.clone());
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let _com = Com::new();
                let load = || Some(cut(&thumbs::picture(&file?, LARGEST_SIDE)?));
                // A damaged file only means that it stays as it is.
                let pieces = std::panic::catch_unwind(std::panic::AssertUnwindSafe(load)).ok().flatten();
                // Nobody waits for it any more if the next photo is shown.
                *found.lock().unwrap() = pieces;
                ctx.request_repaint();
            });
        }
        let Some(detail) = &mut self.detail else { return &[] };
        if let Some(pieces) = detail.found.lock().unwrap().take() {
            detail.waiting = pieces;
        }
        // One in each frame.
        if let Some(Piece { place, inside, image }) = detail.waiting.pop() {
            let image = ctx.load_texture("sharp", image, TextureOptions::LINEAR);
            detail.ready.push(Piece { place, inside, image });
            ctx.request_repaint();
        }
        &detail.ready
    }

    /// The file on the screen: for a sequence, this one frame. Also whether it is only
    /// online. `None` for a folder and for a missing frame.
    pub fn file(&self) -> Option<(&Path, bool)> {
        self.frames.get(self.at)?.as_ref().map(|frame| (frame.path.as_path(), frame.online))
    }

    pub fn is_text(&self) -> bool {
        matches!(self.loaded.get(&0), Some(Loaded::Text(_)))
    }

    /// The photo of several that is shown now.
    pub fn photo(&self) -> Option<&Path> {
        let frame = self.frames.get(self.at).filter(|_| self.photos)?;
        frame.as_ref().map(|frame| frame.path.as_path())
    }

    pub fn toggle_play(&mut self) {
        self.playing = !self.playing && self.is_sequence();
        self.due = Instant::now();
    }

    #[cfg(test)]
    pub fn state(&self) -> (usize, Option<usize>, Option<&str>) {
        let text = match self.loaded.get(&self.at) {
            Some(Loaded::Text(text)) => Some(text.as_str()),
            _ => None,
        };
        (self.at, self.in_texture, text)
    }

    /// How many frames from the current one on are kept ready.
    fn ahead(&self) -> usize {
        let one = self.bytes / self.loaded.len().max(1);
        // The first one is not known yet: a full one.
        let one = if one == 0 { (self.side * self.side) as usize * 3 } else { one };
        (BUDGET / one * 3 / 4).clamp(2, 96).min(self.frames.len())
    }

    /// Takes what was loaded, moves on to the next frame if it is time, and asks for
    /// what is needed next.
    fn advance(&mut self, ctx: &egui::Context, fps: u32) {
        let count = self.frames.len();
        if count == 0 {
            return;
        }
        let done = std::mem::take(&mut self.shared.0.lock().unwrap().done);
        for (frame, loaded) in done {
            self.bytes += bytes_of(&loaded);
            self.loaded.insert(frame, loaded);
        }
        if self.playing {
            let (now, period) = (Instant::now(), Duration::from_secs_f64(1.0 / f64::from(fps.max(1))));
            let next = (self.at + 1) % count;
            // Every frame is shown. If the disk is too slow, it plays slower.
            let ready = self.frames[next].is_none() || self.loaded.contains_key(&next);
            if now >= self.due && ready {
                self.at = next;
                self.due = if now > self.due + period { now + period } else { self.due + period };
            }
            // Without the next frame, the worker that loads it wakes this up.
            if ready {
                ctx.request_repaint_after(self.due.saturating_duration_since(now));
            }
        }
        let ahead = self.ahead();
        let at = self.at;
        // One by one, in both directions.
        let looking = self.photos && !self.playing;
        if self.bytes > BUDGET {
            let bytes = &mut self.bytes;
            self.loaded.retain(|&frame, loaded| {
                let near = if looking { frame.abs_diff(at) <= 2 } else { (frame + count - at) % count < ahead };
                // Those need no memory.
                let keep = near || matches!(loaded, Loaded::Nothing);
                if !keep {
                    *bytes -= bytes_of(loaded);
                }
                keep
            });
        }
        // Everything stays in memory if there is enough.
        let full = self.bytes + self.side as usize * self.side as usize * 4 > BUDGET;
        let range = if full { ahead / 2 } else { ahead };
        let mut work = self.shared.0.lock().unwrap();
        // One that was finished since `done` was taken comes with the next frame.
        let known = |frame: &usize| {
            self.loaded.contains_key(frame) || work.busy.contains(frame) || work.done.iter().any(|(f, _)| f == frame)
        };
        let order: Vec<usize> = match looking {
            true => [at.checked_sub(1), Some(at + 2), Some(at + 1), Some(at)].into_iter().flatten().filter(|&i| i < count).collect(),
            false => (0..range.max(1)).rev().map(|i| (at + i) % count).collect(),
        };
        let wanted: Vec<usize> = order
            .into_iter()
            .filter(|frame| self.frames[*frame].is_some() && !known(frame))
            .collect();
        if work.wanted != wanted {
            work.wanted = wanted;
            drop(work);
            self.shared.1.notify_all();
        }
    }

    /// The frame to show, in a texture. A missing or damaged one keeps the last.
    fn picture(&mut self, ctx: &egui::Context) -> Option<&TextureHandle> {
        if self.in_texture != Some(self.at)
            && let Some(Loaded::Picture(image, _)) = self.loaded.get(&self.at)
        {
            let image = ImageData::Color(image.clone());
            match &mut self.texture {
                Some(texture) => texture.set(image, TextureOptions::LINEAR),
                None => self.texture = Some(ctx.load_texture("preview", image, TextureOptions::LINEAR)),
            }
            self.in_texture = Some(self.at);
        }
        // The name of one photo must not stand below another one.
        let stale = self.photos && self.in_texture != Some(self.at);
        self.texture.as_ref().filter(|_| self.in_texture.is_some() && !stale)
    }

    /// Draws everything into the rest of `ui`. `place` is the position in the list,
    /// and how long that is. Returns whether it should close, or change to full screen.
    pub fn show(&mut self, ui: &mut Ui, folder: &Folder, id: ItemId, place: (usize, usize), thumbs: &mut Thumbs, fps: &mut u32) -> Wish {
        let ctx = ui.ctx().clone();
        self.advance(&ctx, *fps);
        let whole = ui.max_rect();
        ui.painter().rect_filled(whole, 0.0, Color32::BLACK);
        let entry = folder.entry(id);

        let controls = if self.is_sequence() { 44.0 } else { 0.0 };
        let caption = Rect::from_min_max(pos2(whole.left(), whole.bottom() - 40.0), whole.max);
        let timeline = Rect::from_min_max(pos2(whole.left(), caption.top() - controls), pos2(whole.right(), caption.top()));
        let area = Rect::from_min_max(whole.min, pos2(whole.right(), timeline.top())).shrink2(vec2(0.0, 4.0));

        if self.photos && self.look_at != self.at {
            self.look = WHOLE_LOOK;
        }
        self.look_at = self.at;
        if self.detail.as_ref().is_some_and(|detail| detail.at != self.at) {
            self.detail = None;
        }
        let mut wish = Wish::Nothing;
        let mut facts = Vec::new();
        let missing = self.frames.get(self.at).is_some_and(Option::is_none);
        let has_picture = self.draw_picture(ui, area, missing);
        if has_picture {
            // Drawn already.
        } else if let Some(Loaded::Text(text)) = self.loaded.get(&0) {
            let page = area.shrink2(vec2((area.width() * 0.08).min(80.0), 16.0));
            let mut inside = ui.new_child(egui::UiBuilder::new().max_rect(page));
            ScrollArea::both().id_salt(("preview", &entry.name)).auto_shrink(false).show(&mut inside, |ui| {
                ui.add(egui::Label::new(RichText::new(text).monospace().size(14.0)).extend());
            });
        } else {
            let small = if self.is_sequence() || entry.is_dir() { None } else { views::thumbnail(folder, id, thumbs) };
            if let Some(texture) = small {
                let size = texture.resolution_vec2();
                let fit = (area.width() / size.x).min(area.height() / size.y);
                let scale = if size.max_elem() >= thumbs::MAX_SIDE as f32 { fit } else { fit.min(1.0) };
                ui.painter().image(texture.id(), Rect::from_center_size(area.center(), size * scale), icons::WHOLE, Color32::WHITE);
            } else if matches!(self.loaded.get(&self.at), Some(Loaded::Nothing)) || self.frames.is_empty() {
                let square = Rect::from_center_size(area.center() - vec2(0.0, 20.0), vec2(160.0, 160.0));
                views::icon(ui, square, folder, id, thumbs, false);
                let below = square.center_bottom() + vec2(0.0, 26.0);
                let online = self.frames.get(self.at).and_then(Option::as_ref).is_some_and(|frame| frame.online);
                let hint = if online || entry.is_cloud_only() { "Online only. Enter downloads and opens it." } else { "No preview. Enter opens it." };
                ui.painter().text(below, Align2::CENTER_CENTER, hint, FontId::proportional(14.0), theme::WEAK);
            }
        }
        if missing {
            let text = format!("Frame {:0pad$} is missing", self.first + self.at as u32, pad = self.pad);
            ui.painter().text(area.center(), Align2::CENTER_CENTER, text, FontId::proportional(20.0), theme::WARN);
        }

        if let Some(Loaded::Picture(_, Some((width, height)))) = self.loaded.get(&self.at) {
            facts.push(format!("{width} × {height}"));
        }
        // Of the photo itself, if it is one of several.
        let photo = self.frames.get(self.at).and_then(Option::as_ref).filter(|_| self.photos);
        let name = photo.and_then(|photo| photo.path.file_name()).map(|name| name.to_string_lossy().into_owned());
        let name = name.unwrap_or_else(|| entry.name.to_string());
        if !entry.is_dir() {
            facts.push(views::format_size(photo.map_or(entry.size, |photo| photo.size)));
        }
        let (now, all) = if self.photos { (self.at + 1, self.frames.len()) } else { place };
        facts.push(format!("{} of {}", views::format_count(now), views::format_count(all)));
        if !self.is_text() {
            // The same area that zooms and moves the picture.
            let response = ui.interact(area, Id::unique(PICTURE), Sense::click_and_drag());
            let can = self.file().is_some();
            response.context_menu(|ui| wish = for_file(ui, can));
        }
        if self.is_sequence() {
            self.controls(ui, timeline, fps);
        }
        let mut right = caption.right() - 14.0;
        let middle = caption.center().y;
        let mut button = |ui: &Ui, label: &str, glyph: Glyph, tip: &str| {
            let button = Rect::from_center_size(pos2(right - 15.0, middle), vec2(30.0, 28.0));
            right = button.left() - 4.0;
            tool(ui, button, label, glyph).on_hover_text(tip).clicked()
        };
        if button(ui, "Close preview", Glyph::Stop, "Close (Space)") {
            wish = Wish::Close;
        }
        if button(ui, "Full screen", Glyph::FullScreen, "Full screen (F11)") {
            wish = Wish::FullScreen;
        }
        if button(ui, "Open in another program", Glyph::Open, "Open in the default program (Enter)") {
            wish = Wish::Open;
        }
        if self.file().is_some() && button(ui, "Copy", Glyph::Copy, "Copy (Ctrl+C), to paste it somewhere else") {
            wish = Wish::Do(Command::Copy);
        }
        if has_picture {
            if button(ui, "Rotate", Glyph::Rotate, "Rotate (R). Only here, the file stays as it is.") {
                self.rotate();
            }
            if button(ui, "Zoom in", Glyph::ZoomIn, "Zoom in (+ or mouse wheel)") {
                self.zoom_by(1.25);
            }
            if button(ui, "Zoom out", Glyph::ZoomOut, "Zoom out (- or mouse wheel)") {
                self.zoom_by(0.8);
            }
            facts.push(format!("{:.0} %", self.look.zoom / self.real * 100.0));
        }
        let y = caption.center().y;
        let facts = facts.join("    ");
        let width = ui.painter().text(pos2(right - 8.0, y), Align2::RIGHT_CENTER, facts, FontId::proportional(13.0), theme::WEAK).width();
        views::text_elided(ui, caption.left() + 16.0, y, right - width - 40.0 - caption.left(), &name, 14.0, theme::TEXT);
        // Last, so that they lie on top of everything.
        let (before, after) = (self.at > 0 || place.0 > 1, self.at + 1 < self.frames.len() || place.0 < place.1);
        for (there, x, label, glyph, tip, by) in [
            (before, area.left() + 36.0, "Previous", Glyph::ChevronLeft, "Previous (Left arrow or <)", -1),
            (after, area.right() - 36.0, "Next", Glyph::ChevronRight, "Next (Right arrow or >)", 1),
        ] {
            let button = Rect::from_center_size(pos2(x, area.center().y), vec2(48.0, 48.0));
            if !there {
                continue;
            }
            let response = ui.interact(button, Id::unique(("preview", label)), Sense::click());
            response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
            let shade = if response.hovered() { theme::PURPLE } else { Color32::from_black_alpha(140) };
            ui.painter().circle_filled(button.center(), 24.0, shade);
            glyphs::paint(ui, button.center(), 26.0, glyph, Color32::WHITE);
            if response.on_hover_text(tip).clicked() {
                wish = Wish::Go(by);
            }
        }
        wish
    }

    fn controls(&mut self, ui: &mut Ui, bar: Rect, fps: &mut u32) {
        let y = bar.center().y;
        let button = Rect::from_center_size(pos2(bar.left() + 30.0, y), vec2(32.0, 30.0));
        let (label, glyph) = if self.playing { ("Pause", Glyph::Pause) } else { ("Play", Glyph::Play) };
        if tool(ui, button, label, glyph).on_hover_text(format!("{label} (P)")).clicked() {
            self.toggle_play();
        }
        let number = format!("{:0pad$}", self.first + self.at as u32, pad = self.pad);
        ui.painter().text(pos2(button.right() + 12.0, y), Align2::LEFT_CENTER, number, FontId::monospace(14.0), theme::TEXT);

        let speed = Rect::from_center_size(pos2(bar.right() - 48.0, y), vec2(68.0, 28.0));
        let text = format!("{fps} fps");
        let response = ui.interact(speed, Id::unique("preview speed"), Sense::click());
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &text));
        let fill = if response.hovered() { theme::SELECTED } else { theme::colors().raised };
        ui.painter().rect_filled(speed, 6.0, fill);
        ui.painter().text(speed.center(), Align2::CENTER_CENTER, &text, FontId::proportional(13.0), theme::TEXT);
        if response.on_hover_text("Click to change the speed").clicked() {
            *fps = SPEEDS.into_iter().find(|&s| s > *fps).unwrap_or(SPEEDS[0]);
        }

        let digits = self.pad.max(4) as f32 * 9.0;
        let line = Rect::from_min_max(pos2(button.right() + 28.0 + digits, y - 3.0), pos2(speed.left() - 20.0, y + 3.0));
        if line.width() < 40.0 {
            return;
        }
        let count = self.frames.len();
        let x = |frame: usize| line.left() + line.width() * frame as f32 / count as f32;
        let part = |from: usize, to: usize| {
            // Also visible if it is thinner than a pixel.
            Rect::from_min_max(pos2(x(from), line.top()), pos2(x(to).max(x(from) + 1.5), line.bottom()))
        };
        ui.painter().rect_filled(line, 3.0, theme::colors().raised);
        for (from, to) in runs(count, |i| self.loaded.contains_key(&i)) {
            ui.painter().rect_filled(part(from, to), 0.0, theme::SELECTED);
        }
        for (from, to) in runs(count, |i| self.frames[i].is_none()) {
            ui.painter().rect_filled(part(from, to), 0.0, theme::WARN);
        }
        let knob = pos2((x(self.at) + x(self.at + 1)) / 2.0, y);
        ui.painter().circle_filled(knob, 7.0, theme::OUTLINE);
        let response = ui.interact(line.expand2(vec2(8.0, 12.0)), Id::unique("preview timeline"), Sense::click_and_drag());
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Slider, true, "Timeline"));
        if let Some(Pos2 { x, .. }) = response.interact_pointer_pos().filter(|_| response.is_pointer_button_down_on()) {
            let share = ((x - line.left()) / line.width()).clamp(0.0, 1.0);
            self.at = ((share * count as f32) as usize).min(count - 1);
            self.playing = false;
            ui.ctx().request_repaint();
        }
    }
}

/// What a click in the preview asks the window for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Wish {
    Nothing,
    Close,
    FullScreen,
    /// In the default program.
    Open,
    /// For the file on the screen: Copy, CopyPath, OpenWith or Properties.
    Do(Command),
    /// To the next (1) or previous (-1) picture.
    Go(isize),
}

/// The right-click menu.
fn for_file(ui: &mut Ui, can: bool) -> Wish {
    menu::prepare(ui);
    let mut wish = Wish::Nothing;
    let command = |ui: &mut Ui, what: Command, wish: &mut Wish| {
        if menu::item(ui, Some(what.glyph()), what.label(), what.keys(), can).clicked() {
            *wish = Wish::Do(what);
        }
    };
    command(ui, Command::Copy, &mut wish);
    command(ui, Command::CopyPath, &mut wish);
    menu::divider(ui);
    if menu::item(ui, Some(Glyph::Open), "Open in default program", "Enter", true).clicked() {
        wish = Wish::Open;
    }
    command(ui, Command::OpenWith, &mut wish);
    menu::divider(ui);
    command(ui, Command::Properties, &mut wish);
    wish
}

fn tool(ui: &Ui, rect: Rect, label: &str, glyph: Glyph) -> egui::Response {
    let response = ui.interact(rect, Id::unique(("preview button", rect.left() as i32, glyph)), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    if response.hovered() {
        ui.painter().rect_filled(rect, 6.0, theme::colors().raised);
    }
    glyphs::paint(ui, rect.center(), 18.0, glyph, glyphs::tint(true, response.hovered()));
    response
}

/// Cuts a picture into pieces that graphics cards can take quickly.
fn cut(image: &ColorImage) -> Vec<Piece<ColorImage>> {
    const SIDE: usize = 2048;
    let (width, height) = (image.width(), image.height());
    let mut pieces = Vec::new();
    for top in (0..height).step_by(SIDE) {
        for left in (0..width).step_by(SIDE) {
            let (right, bottom) = ((left + SIDE).min(width), (top + SIDE).min(height));
            // One more pixel on each side, so that no line shows between them.
            let (x0, y0, x1, y1) = (left.saturating_sub(1), top.saturating_sub(1), (right + 1).min(width), (bottom + 1).min(height));
            let rows = (y0..y1).flat_map(|y| &image.pixels()[y * width + x0..y * width + x1]).copied();
            let size = [x1 - x0, y1 - y0];
            let part = |x: usize, y: usize, of: [usize; 2]| pos2(x as f32 / of[0] as f32, y as f32 / of[1] as f32);
            let all = [width, height];
            pieces.push(Piece {
                place: Rect::from_min_max(part(left, top, all), part(right, bottom, all)),
                inside: Rect::from_min_max(part(left - x0, top - y0, size), part(right - x0, bottom - y0, size)),
                image: ColorImage::new(size, rows.collect()),
            });
        }
    }
    // The last one is shown first.
    pieces.reverse();
    pieces
}

/// Neighbours for which `test` is true, as `from..to`.
fn runs(count: usize, test: impl Fn(usize) -> bool) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for i in (0..count).filter(|&i| test(i)) {
        match runs.last_mut() {
            Some(last) if last.1 == i => last.1 += 1,
            _ => runs.push((i, i + 1)),
        }
    }
    runs
}

/// One place for each frame number.
fn with_gaps<T>(files: Vec<T>, first: u32, last: u32, missing: &[(u32, u32)]) -> Vec<Option<T>> {
    let gone: usize = missing.iter().map(|(a, b)| (b - a + 1) as usize).sum();
    if files.len() + gone != (last - first) as usize + 1 {
        // The same number twice, such as 1 and 01.
        return files.into_iter().map(Some).collect();
    }
    let mut files = files.into_iter();
    (first..=last).map(|n| if missing.iter().any(|&(a, b)| (a..=b).contains(&n)) { None } else { files.next() }).collect()
}

fn bytes_of(loaded: &Loaded) -> usize {
    match loaded {
        Loaded::Picture(image, _) => image.width() * image.height() * 4,
        Loaded::Text(text) => text.len(),
        Loaded::Nothing => 0,
    }
}

fn worker(shared: &Shared, frames: &[Option<Frame>], side: u32, measure: bool, ctx: &egui::Context) {
    let _com = Com::new();
    let (work, wake) = &**shared;
    if frames.len() == 1 {
        // Someone who holds an arrow key down is not interested in this one.
        let wait = wake.wait_timeout_while(work.lock().unwrap(), Duration::from_millis(60), |work| !work.quit);
        drop(wait);
    }
    loop {
        let frame = {
            let mut work = work.lock().unwrap();
            loop {
                if work.quit {
                    return;
                }
                if let Some(frame) = work.wanted.pop() {
                    work.busy.insert(frame);
                    break frame;
                }
                work = wake.wait(work).unwrap();
            }
        };
        let file = frames[frame].as_ref().map(|frame| frame.path.as_path());
        // A damaged file must not take the thread down with it.
        let load = || file.map_or(Loaded::Nothing, |file| load(file, side, measure || frame == 0));
        let loaded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(load)).unwrap_or(Loaded::Nothing);
        let mut work = work.lock().unwrap();
        work.busy.remove(&frame);
        if work.quit {
            return;
        }
        work.done.push((frame, loaded));
        drop(work);
        ctx.request_repaint();
    }
}

fn load(file: &Path, side: u32, measure: bool) -> Loaded {
    let ext = file.extension().map(|ext| ext.to_string_lossy().to_lowercase()).unwrap_or_default();
    if thumbs::is_supported(&ext) {
        if let Some(image) = thumbs::picture(file, side) {
            let size = if measure { thumbs::dimensions(file) } else { None };
            return Loaded::Picture(Arc::new(image), size);
        }
        return Loaded::Nothing;
    }
    text_of(file).map_or(Loaded::Nothing, Loaded::Text)
}

/// The start of a text file. `None` if it is something else.
fn text_of(file: &Path) -> Option<String> {
    let mut bytes = Vec::new();
    std::fs::File::open(winfs::long_path(file)).ok()?.take(TEXT_BYTES).read_to_end(&mut bytes).ok()?;
    let cut = bytes.len() as u64 == TEXT_BYTES;
    let mut text = match &bytes[..] {
        [0xFF, 0xFE, rest @ ..] => {
            let units = rest.as_chunks::<2>().0.iter().map(|&b| u16::from_le_bytes(b));
            char::decode_utf16(units).map(|c| c.unwrap_or('\u{FFFD}')).collect()
        }
        _ if bytes.contains(&0) => return None,
        _ => match std::str::from_utf8(&bytes) {
            Ok(text) => text.to_owned(),
            // Only the last letter was cut in half.
            Err(e) if cut && e.valid_up_to() + 4 > bytes.len() => String::from_utf8_lossy(&bytes[..e.valid_up_to()]).into(),
            // An old code page, where most letters are the same.
            Err(_) => String::from_utf8_lossy(&bytes).into(),
        },
    };
    if text.is_empty() {
        return None;
    }
    text = text.trim_start_matches('\u{FEFF}').replace('\t', "    ");
    if cut {
        text.push_str("\n…");
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_with_gaps() {
        let files = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        let slots = with_gaps(files(&["3", "4", "7"]), 3, 7, &[(5, 6)]);
        let names: Vec<_> = slots.iter().map(|s| s.as_ref().map(|p| p.to_str().unwrap())).collect();
        assert_eq!(names, [Some("3"), Some("4"), None, None, Some("7")]);
        assert_eq!(with_gaps(files(&["1", "01", "2"]), 1, 2, &[]).len(), 3);
        assert_eq!(runs(6, |i| i != 2 && i != 5), [(0, 2), (3, 5)]);
    }

    #[test]
    fn pieces_fit_together() {
        let (width, height) = (2500, 2049);
        let color = |x: usize, y: usize| Color32::from_rgb((x % 251) as u8, (y % 241) as u8, (x / 251) as u8);
        let pixels = (0..height).flat_map(|y| (0..width).map(move |x| color(x, y))).collect();
        let pieces = cut(&ColorImage::new([width, height], pixels));
        assert_eq!(pieces.len(), 4);
        let mut area = 0.0;
        for Piece { place, inside, image } in &pieces {
            area += place.area();
            // The corner pixel is the same one in the piece and in the picture.
            let x = (place.min.x * width as f32).round() as usize;
            let y = (place.min.y * height as f32).round() as usize;
            let (px, py) = (inside.min.x * image.width() as f32, inside.min.y * image.height() as f32);
            let at = py.round() as usize * image.width() + px.round() as usize;
            assert_eq!(image.pixels()[at], color(x, y));
            let real = place.size() * vec2(width as f32, height as f32);
            let own = inside.size() * vec2(image.width() as f32, image.height() as f32);
            assert!((real - own).length() < 0.1);
        }
        assert!((area - 1.0).abs() < 1e-4);
    }

    #[test]
    fn text_files() {
        let dir = std::env::temp_dir().join(format!("fastfiles-text-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let text = |bytes: &[u8]| {
            std::fs::write(dir.join("x"), bytes).unwrap();
            text_of(&dir.join("x"))
        };
        assert_eq!(text("hé\tyou".as_bytes()).as_deref(), Some("hé    you"));
        assert_eq!(text(b"\xFF\xFEh\0i\0").as_deref(), Some("hi"));
        assert_eq!(text(b"MZ\0\0binary"), None);
        assert_eq!(text(b""), None);
        assert_eq!(text_of(&dir.join("gone")), None);
        // Cut in the middle of a letter.
        let long = text("é".repeat(40_000).split_at(80_000).0.as_bytes()).unwrap();
        assert!(long.ends_with("é\n…"), "{:?}", long.chars().rev().take(3).collect::<String>());
        let odd = text(format!("a{}", "é".repeat(40_000)).as_bytes()).unwrap();
        assert!(odd.ends_with("é\n…"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

//! The large preview that Space opens: photos, text, and image sequences that play.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align2, Color32, ColorImage, FontId, Id, ImageData, Pos2, Rect, RichText, ScrollArea, Sense, TextureHandle,
    TextureOptions, Ui, pos2, vec2,
};

use crate::folder::{Folder, ItemId};
use crate::glyphs::{self, Glyph};
use crate::places::Com;
use crate::thumbs::{self, Thumbs};
use crate::{icons, theme, views, winfs};

/// Decoded frames may use this much memory.
const BUDGET: usize = 512 << 20;
/// Frames of a sequence are not decoded larger than this, so that they play.
const FRAME_SIDE: u32 = 1920;
/// This much of a text file is shown.
const TEXT_BYTES: u64 = 64 << 10;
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

pub struct Preview {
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
        }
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

        let side = self.side as f32;
        let mut facts = Vec::new();
        let missing = self.frames.get(self.at).is_some_and(Option::is_none);
        if let Some(texture) = self.picture(&ctx) {
            let size = texture.resolution_vec2();
            let real = size / ctx.pixels_per_point();
            let fit = (area.width() / real.x).min(area.height() / real.y);
            // Small pictures are not blown up. Large ones were already made smaller.
            let scale = if size.max_elem() >= side { fit } else { fit.min(1.0) };
            let tint = if missing { Color32::from_gray(70) } else { Color32::WHITE };
            ui.painter().image(texture.id(), Rect::from_center_size(area.center(), real * scale), icons::WHOLE, tint);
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
        let mut wish = Wish::Nothing;
        if self.is_sequence() {
            self.controls(ui, timeline, fps);
        }
        let mut right = caption.right() - 14.0;
        for (label, glyph, tip, then) in [
            ("Close preview", Glyph::Stop, "Close (Space)", Wish::Close),
            ("Full screen", Glyph::Open, "Full screen (F11)", Wish::FullScreen),
        ] {
            let button = Rect::from_center_size(pos2(right - 15.0, caption.center().y), vec2(30.0, 28.0));
            if tool(ui, button, label, glyph).on_hover_text(tip).clicked() {
                wish = then;
            }
            right = button.left() - 6.0;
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
    /// To the next (1) or previous (-1) picture.
    Go(isize),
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
        let load = || file.map_or(Loaded::Nothing, |file| load(file, side, measure));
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

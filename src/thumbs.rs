//! Thumbnails: decoded on worker threads, uploaded a few per frame by the UI.
//!
//! Each frame the UI replaces the whole work queue with what is visible right
//! now, so scrolling fast never builds up a backlog.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

use crossbeam_channel::{Receiver, Sender};
use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};
use image::{DynamicImage, ImageDecoder, ImageReader, Limits, metadata::Orientation};

use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::{
    BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits,
    GetObjectW, ReleaseDC,
};
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_THUMBNAILONLY,
};
use windows::core::HSTRING;

use crate::icons::is_video_extension;
use crate::places::Com;
use crate::winfs;

/// Longest side of a thumbnail in pixels.
const MAX_SIDE: u32 = 256;
const UPLOADS_PER_FRAME: usize = 6;
/// Decoded images waiting for upload. Workers pause when this is full.
const BACKLOG: usize = 16;
const CACHE_BYTES: usize = 128 << 20;
/// Refuse images that need more memory than this to decode.
const MAX_DECODE_BYTES: u64 = 512 << 20;

/// Path and modification time, so a changed file gets a new thumbnail.
pub type Key = (PathBuf, u64);

/// Whether a file of this type can have a real thumbnail.
pub fn is_supported(ext_lower: &str) -> bool {
    can_decode(ext_lower) || asks_windows(ext_lower)
}

/// Videos and image formats that Windows, or a program installed in it, can read.
fn asks_windows(ext_lower: &str) -> bool {
    is_video_extension(ext_lower)
        || matches!(
            ext_lower,
            "heic" | "heif" | "avif" | "jfif" | "jxr" | "psd" | "cr2" | "cr3" | "nef" | "arw" | "dng"
                | "orf" | "rw2" | "raf"
        )
}

pub fn can_decode(ext_lower: &str) -> bool {
    matches!(
        ext_lower,
        "png" | "jpg" | "jpeg" | "jpe" | "gif" | "bmp" | "webp" | "tif" | "tiff" | "tga" | "ico"
            | "hdr" | "exr"
    )
}

#[derive(Default)]
struct Queue {
    waiting: Vec<Key>,
    /// Being decoded, or decoded and not yet picked up by the UI.
    in_flight: HashSet<Key>,
    quit: bool,
}

type Shared = Arc<(Mutex<Queue>, Condvar)>;

struct Slot {
    /// `None` when the file could not be decoded.
    texture: Option<TextureHandle>,
    last_used: u64,
}

pub struct Thumbs {
    shared: Shared,
    results: Receiver<(Key, Option<ColorImage>)>,
    cache: HashMap<Key, Slot>,
    cached_bytes: usize,
    wanted: Vec<Key>,
    frame: u64,
}

impl Thumbs {
    pub fn new(ctx: &egui::Context) -> Self {
        let shared = Shared::default();
        let (tx, results) = crossbeam_channel::bounded(BACKLOG);
        let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
        for i in 0..(cores / 2).clamp(2, 8) {
            let (shared, tx, ctx) = (shared.clone(), tx.clone(), ctx.clone());
            std::thread::Builder::new()
                .name(format!("thumb-{i}"))
                .spawn(move || worker(&shared, &tx, &ctx))
                .expect("could not start a thumbnail thread");
        }
        Self {
            shared,
            results,
            cache: HashMap::new(),
            cached_bytes: 0,
            wanted: Vec::new(),
            frame: 0,
        }
    }

    /// Call once at the start of each frame.
    pub fn begin_frame(&mut self, ctx: &egui::Context) {
        self.frame += 1;
        let ready: Vec<_> = self.results.try_iter().take(UPLOADS_PER_FRAME).collect();
        if !ready.is_empty() {
            let mut queue = self.shared.0.lock().unwrap();
            for (key, _) in &ready {
                queue.in_flight.remove(key);
            }
        }
        for (key, image) in ready {
            let texture = image.map(|image| {
                self.cached_bytes += image.width() * image.height() * 4;
                ctx.load_texture("thumb", image, TextureOptions::LINEAR)
            });
            let slot = Slot { texture, last_used: self.frame };
            if let Some(old) = self.cache.insert(key, slot) {
                self.cached_bytes -= slot_bytes(&old);
            }
        }
        if !self.results.is_empty() {
            ctx.request_repaint();
        }
        self.evict();
    }

    /// The thumbnail if it is ready. Otherwise it is queued.
    pub fn get(&mut self, key: Key) -> Option<TextureHandle> {
        match self.cache.get_mut(&key) {
            Some(slot) => {
                slot.last_used = self.frame;
                slot.texture.clone()
            }
            None => {
                self.wanted.push(key);
                None
            }
        }
    }

    /// Call once at the end of each frame.
    pub fn end_frame(&mut self) {
        // Workers take from the end, so reverse to load top to bottom.
        self.wanted.reverse();
        let (queue, wake) = &*self.shared;
        let mut queue = queue.lock().unwrap();
        self.wanted.retain(|key| !queue.in_flight.contains(key));
        std::mem::swap(&mut queue.waiting, &mut self.wanted);
        let work = !queue.waiting.is_empty();
        drop(queue);
        self.wanted.clear();
        if work {
            wake.notify_all();
        }
    }

    pub fn ready_count(&self) -> usize {
        self.cache.values().filter(|slot| slot.texture.is_some()).count()
    }

    fn evict(&mut self) {
        if self.cached_bytes <= CACHE_BYTES {
            return;
        }
        let mut ages: Vec<(u64, Key)> = self
            .cache
            .iter()
            .filter(|(_, slot)| slot.last_used + 2 < self.frame)
            .map(|(key, slot)| (slot.last_used, key.clone()))
            .collect();
        ages.sort_unstable_by_key(|(age, _)| *age);
        for (_, key) in ages {
            if self.cached_bytes <= CACHE_BYTES * 3 / 4 {
                break;
            }
            if let Some(slot) = self.cache.remove(&key) {
                self.cached_bytes -= slot_bytes(&slot);
            }
        }
    }
}

impl Drop for Thumbs {
    fn drop(&mut self) {
        let mut queue = self.shared.0.lock().unwrap();
        queue.quit = true;
        queue.waiting.clear();
        drop(queue);
        self.shared.1.notify_all();
    }
}

fn slot_bytes(slot: &Slot) -> usize {
    slot.texture.as_ref().map_or(0, |t| { let [w, h] = t.resolution(); w * h * 4 })
}

fn worker(shared: &Shared, tx: &Sender<(Key, Option<ColorImage>)>, ctx: &egui::Context) {
    winfs::lower_thread_priority();
    let _com = Com::new();
    let (queue, wake) = &**shared;
    loop {
        let key = {
            let mut queue = queue.lock().unwrap();
            loop {
                if queue.quit {
                    return;
                }
                if let Some(key) = queue.waiting.pop() {
                    queue.in_flight.insert(key.clone());
                    break key;
                }
                queue = wake.wait(queue).unwrap();
            }
        };
        // A broken file must not take the worker down with it.
        let image = std::panic::catch_unwind(|| thumbnail(&key.0)).ok().flatten();
        // Wake the UI first: `send` waits while the backlog is full.
        ctx.request_repaint();
        if tx.send((key, image)).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

fn thumbnail(path: &Path) -> Option<ColorImage> {
    let ext = path.extension()?.to_string_lossy().to_lowercase();
    if can_decode(&ext) { decode(path) } else { from_windows(path) }
}

/// The thumbnail that File Explorer shows. Needs COM on the current thread.
fn from_windows(path: &Path) -> Option<ColorImage> {
    let size = SIZE { cx: MAX_SIDE as i32, cy: MAX_SIDE as i32 };
    // SAFETY: COM calls on live objects; the bitmap and the device context are
    // released, and the pixel buffer has the size that the header promises.
    unsafe {
        let item: IShellItemImageFactory =
            SHCreateItemFromParsingName(&HSTRING::from(path), None).ok()?;
        let bitmap = item.GetImage(size, SIIGBF_THUMBNAILONLY).ok()?;
        let mut info = BITMAP::default();
        let header = size_of::<BITMAP>() as i32;
        GetObjectW(bitmap.into(), header, Some((&raw mut info).cast()));
        let (width, height) = (info.bmWidth.max(0) as usize, info.bmHeight.unsigned_abs() as usize);
        let mut pixels = vec![0u8; width * height * 4];
        let mut format = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                // Negative: the first row is the top one.
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let screen = GetDC(None);
        let buffer = Some(pixels.as_mut_ptr().cast());
        let rows = GetDIBits(screen, bitmap, 0, height as u32, buffer, &mut format, DIB_RGB_COLORS);
        ReleaseDC(None, screen);
        let _ = DeleteObject(bitmap.into());
        if rows == 0 || pixels.is_empty() {
            return None;
        }
        // Blue comes first, and videos leave the transparency at zero.
        let opaque = pixels.as_chunks::<4>().0.iter().all(|p| p[3] == 0);
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
            if opaque {
                pixel[3] = 255;
            }
        }
        Some(ColorImage::from_rgba_premultiplied([width, height], &pixels))
    }
}

/// Width times height, without decoding the image.
pub fn pixel_count(path: &Path) -> Option<u64> {
    let reader = ImageReader::open(winfs::long_path(path)).ok()?.with_guessed_format().ok()?;
    let (width, height) = reader.into_dimensions().ok()?;
    Some(width as u64 * height as u64)
}

/// Reads an image the right way up and ready to be shown, not larger than `max_side`.
pub fn read_image(path: &Path, max_side: Option<u32>) -> Option<DynamicImage> {
    let mut reader =
        ImageReader::open(winfs::long_path(path)).ok()?.with_guessed_format().ok()?;
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().ok()?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder).ok()?;
    if let Some(side) = max_side
        && (image.width() > side || image.height() > side)
    {
        image = image.thumbnail(side, side);
    }
    image.apply_orientation(orientation);

    // EXR and HDR hold linear light, which looks far too dark if shown as is.
    if matches!(image, DynamicImage::ImageRgb32F(_) | DynamicImage::ImageRgba32F(_)) {
        let mut float = image.into_rgba32f();
        for pixel in float.pixels_mut() {
            for channel in &mut pixel.0[..3] {
                *channel = channel.clamp(0.0, 1.0).powf(1.0 / 2.2);
            }
        }
        image = DynamicImage::ImageRgba32F(float);
    }
    Some(image)
}

fn decode(path: &Path) -> Option<ColorImage> {
    let rgba = read_image(path, Some(MAX_SIDE))?.into_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    Some(ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_and_survives_bad_files() {
        let dir = std::env::temp_dir().join(format!("fastfiles-thumb-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("good.png");
        image::RgbImage::from_pixel(1000, 500, image::Rgb([200, 10, 10])).save(&good).unwrap();
        let bad = dir.join("bad.png");
        std::fs::write(&bad, b"\x89PNG\r\n\x1a\nnot really").unwrap();
        assert_eq!(decode(&good).unwrap().resolution(), [256, 128]);
        assert!(decode(&bad).is_none());
        assert!(decode(&dir.join("gone.png")).is_none());

        // Windows can read a PNG too, which tests the other way without a video.
        let _com = Com::new();
        let image = from_windows(&good).unwrap();
        assert_eq!(image.width(), 2 * image.height());
        let middle = image.pixels()[image.pixels().len() / 2 + image.width() / 2];
        assert!(middle.r() > 180 && middle.b() < 40 && middle.a() == 255, "{middle:?}");
        std::fs::write(dir.join("bad.mp4"), b"no video").unwrap();
        assert!(from_windows(&dir.join("bad.mp4")).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

//! Thumbnails and the icons of Windows: loaded on worker threads, uploaded a few
//! per frame by the UI.
//!
//! Each frame the UI replaces the whole work queue with what is visible right
//! now, so scrolling fast never builds up a backlog.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};
use image::{DynamicImage, ImageDecoder, ImageReader, Limits, metadata::Orientation};

use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::{
    BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits,
    GetObjectW, HBITMAP, ReleaseDC,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SHCreateItemFromIDList, SHCreateItemFromParsingName, SHSimpleIDListFromPath,
    SIIGBF_ICONONLY, SIIGBF_THUMBNAILONLY,
};
use windows::core::HSTRING;

use crate::{artwork, blend, exif};
use crate::icons::is_video_extension;
use crate::places::Com;
use crate::winfs::{self, ATTR_CLOUD_ONLY, ATTR_DIRECTORY, ATTR_HIDDEN, RawEntry};

/// Longest side of a thumbnail in pixels.
pub const MAX_SIDE: u32 = 256;
const UPLOADS_PER_FRAME: usize = 6;
/// Decoded images waiting for upload. Workers pause when this is full.
const BACKLOG: usize = 16;
const CACHE_BYTES: usize = 128 << 20;
/// Refuse images that need more memory than this to decode.
const MAX_DECODE_BYTES: u64 = 512 << 20;

/// Which icon of Windows.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum IconOf {
    /// Of a file with an icon of its own, such as a program. With its modification
    /// time, so that a changed file gets a new one.
    File(PathBuf, u64),
    /// Of all files with this extension.
    Type(String),
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Key {
    /// Of a file, with its modification time.
    Picture(PathBuf, u64),
    /// A photo inside of this folder.
    Inside(PathBuf, u64),
    /// With the size in screen pixels.
    Icon(IconOf, u32),
}

/// Each kind of work has its own threads. A shortcut to a computer that is off can
/// block one for a long time, which must not hold up anything else.
const LANES: [(&str, usize); 5] =
    [("picture", 8), ("photo inside", 2), ("file icon", 3), ("type icon", 1), ("shortcut", 4)];

impl Key {
    fn lane(&self) -> usize {
        match self {
            Self::Picture(..) => 0,
            Self::Inside(..) => 1,
            Self::Icon(IconOf::File(path, _), _) => {
                let is_link = path.extension().is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("lnk") || ext.eq_ignore_ascii_case("url")
                });
                if is_link { 4 } else { 2 }
            }
            Self::Icon(IconOf::Type(_), _) => 3,
        }
    }
}

/// Whether a file of this type can have a real thumbnail.
pub fn is_supported(ext_lower: &str) -> bool {
    can_decode(ext_lower)
        || asks_windows(ext_lower)
        || exif::is_raw(ext_lower)
        || matches!(ext_lower, "blend" | "psd" | "psb" | "dpx")
}

/// Pictures that the viewer of FastFiles opens. Not GIFs, because it does not move them.
pub fn is_photo(ext_lower: &str) -> bool {
    (can_decode(ext_lower) && !matches!(ext_lower, "gif" | "ico"))
        || matches!(ext_lower, "heic" | "heif" | "avif" | "jfif" | "jxr" | "dpx")
        || exif::is_raw(ext_lower)
}

/// Videos and image formats that Windows, or a program installed in it, can read.
fn asks_windows(ext_lower: &str) -> bool {
    is_video_extension(ext_lower)
        || matches!(ext_lower, "heic" | "heif" | "avif" | "jfif" | "jxr")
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

#[derive(Default)]
struct Lane {
    shared: Shared,
    /// Asked for in this frame.
    wanted: Vec<Key>,
    /// The threads start when there is something to do.
    started: bool,
}

struct Slot {
    /// `None` when the file could not be decoded.
    texture: Option<TextureHandle>,
    last_used: u64,
}

pub struct Thumbs {
    lanes: [Lane; LANES.len()],
    results: Receiver<(Key, Option<ColorImage>)>,
    tx: Sender<(Key, Option<ColorImage>)>,
    ctx: egui::Context,
    cache: HashMap<Key, Slot>,
    cached_bytes: usize,
    /// The size in which each icon was loaded last.
    sizes: HashMap<IconOf, u32>,
    /// Show the icons of Windows for files.
    pub app_icons: bool,
    frame: u64,
}

impl Thumbs {
    pub fn new(ctx: &egui::Context) -> Self {
        let (tx, results) = crossbeam_channel::bounded(BACKLOG);
        Self {
            lanes: Default::default(),
            results,
            tx,
            ctx: ctx.clone(),
            cache: HashMap::new(),
            cached_bytes: 0,
            sizes: HashMap::new(),
            app_icons: true,
            frame: 0,
        }
    }

    /// Call once at the start of each frame.
    pub fn begin_frame(&mut self, ctx: &egui::Context) {
        self.frame += 1;
        let ready: Vec<_> = self.results.try_iter().take(UPLOADS_PER_FRAME).collect();
        for (key, image) in ready {
            self.lanes[key.lane()].shared.0.lock().unwrap().in_flight.remove(&key);
            if let (Key::Icon(of, pixels), Some(_)) = (&key, &image) {
                self.sizes.insert(of.clone(), *pixels);
            }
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

    /// An icon of Windows in exactly this many pixels. Until it is there: the same
    /// one in another size, if there is one.
    pub fn icon(&mut self, of: IconOf, pixels: u32) -> Option<TextureHandle> {
        let key = Key::Icon(of, pixels);
        if self.cache.contains_key(&key) {
            return self.get(key);
        }
        let Key::Icon(of, _) = &key else { return None };
        let other = self.sizes.get(of).and_then(|&size| self.cache.get(&Key::Icon(of.clone(), size)));
        let other = other.and_then(|slot| slot.texture.clone());
        self.lanes[key.lane()].wanted.push(key);
        other
    }

    /// The picture if it is ready. Otherwise it is queued.
    pub fn get(&mut self, key: Key) -> Option<TextureHandle> {
        match self.cache.get_mut(&key) {
            Some(slot) => {
                slot.last_used = self.frame;
                slot.texture.clone()
            }
            None => {
                self.lanes[key.lane()].wanted.push(key);
                None
            }
        }
    }

    /// Call once at the end of each frame.
    pub fn end_frame(&mut self) {
        let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
        for (lane, (name, threads)) in self.lanes.iter_mut().zip(LANES) {
            if !lane.started && !lane.wanted.is_empty() {
                lane.started = true;
                for i in 0..threads.min((cores / 2).max(2)) {
                    let (shared, tx, ctx) = (lane.shared.clone(), self.tx.clone(), self.ctx.clone());
                    std::thread::Builder::new()
                        .name(format!("{name} {i}"))
                        .spawn(move || worker(&shared, &tx, &ctx))
                        .expect("could not start a thread");
                }
            }
            // Workers take from the end, so reverse to load top to bottom.
            lane.wanted.reverse();
            let (queue, wake) = &*lane.shared;
            let mut queue = queue.lock().unwrap();
            lane.wanted.retain(|key| !queue.in_flight.contains(key));
            std::mem::swap(&mut queue.waiting, &mut lane.wanted);
            let work = !queue.waiting.is_empty();
            drop(queue);
            lane.wanted.clear();
            if work {
                wake.notify_all();
            }
        }
    }

    pub fn ready_count(&self) -> usize {
        self.cache.iter().filter(|(key, slot)| matches!(key, Key::Picture(..)) && slot.texture.is_some()).count()
    }

    #[cfg(test)]
    pub fn has(&self, wanted: impl Fn(&Key) -> bool) -> bool {
        self.cache.iter().any(|(key, slot)| wanted(key) && slot.texture.is_some())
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
        for lane in &self.lanes {
            let mut queue = lane.shared.0.lock().unwrap();
            queue.quit = true;
            queue.waiting.clear();
            drop(queue);
            lane.shared.1.notify_all();
        }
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
                // The same icon can be wanted by many files.
                if let Some(key) = queue.waiting.pop() {
                    if queue.in_flight.insert(key.clone()) {
                        break key;
                    }
                    continue;
                }
                queue = wake.wait(queue).unwrap();
            }
        };
        // A broken file must not take the worker down with it.
        let image = std::panic::catch_unwind(|| load(&key)).ok().flatten();
        // Wake the UI first: `send` waits while the backlog is full.
        ctx.request_repaint();
        if tx.send((key, image)).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

fn load(key: &Key) -> Option<ColorImage> {
    match key {
        Key::Picture(path, _) => picture(path, MAX_SIDE),
        Key::Inside(folder, _) => photos_in(folder).iter().find_map(|photo| decode(photo, MAX_SIDE)),
        Key::Icon(of, pixels) => icon(of, *pixels as i32),
    }
}

/// For measuring with real files from outside.
#[doc(hidden)]
pub fn preview_for_test(path: &Path) -> Option<ColorImage> {
    picture(path, MAX_SIDE)
}

/// What the file looks like, at most `side` pixels wide and high. Needs COM on the
/// current thread.
pub fn picture(path: &Path, side: u32) -> Option<ColorImage> {
    let ext = path.extension()?.to_string_lossy().to_lowercase();
    match ext.as_str() {
        "blend" => blend::preview(path),
        ext if can_decode(ext) => decode(path, side),
        "dpx" => artwork::dpx(path, side),
        // Windows can only read these if a program for them is installed.
        "psd" | "psb" => artwork::photoshop(path, side).or_else(|| from_windows(path, side)),
        ext if exif::is_raw(ext) => exif::preview(path, side).or_else(|| from_windows(path, side)),
        _ => from_windows(path, side),
    }
}

/// The first photos of a folder by name. The second one is for when the first is damaged.
fn photos_in(folder: &Path) -> Vec<PathBuf> {
    /// Looking through a huge folder, or one on a slow NAS, ends after this.
    const TIME: Duration = Duration::from_millis(1500);
    let (start, stop) = (Instant::now(), AtomicBool::new(false));
    let mut best: Vec<(String, PathBuf)> = Vec::new();
    let mut look = |entries: &[RawEntry]| {
        let photos = entries.iter().filter(|e| {
            let ext = e.name.rsplit_once('.').map(|(_, ext)| ext.to_lowercase()).unwrap_or_default();
            e.attrs & (ATTR_DIRECTORY | ATTR_HIDDEN | ATTR_CLOUD_ONLY) == 0 && ext != "ico" && can_decode(&ext)
        });
        best = photos.map(|e| (e.name.to_lowercase(), folder.join(&e.name))).collect();
        best.sort_unstable();
        best.truncate(2);
    };
    let all = winfs::scan(folder, &stop, |some| {
        if start.elapsed() > TIME {
            look(some);
            stop.store(true, Ordering::Relaxed);
        }
    });
    if let Ok(all) = all {
        look(&all);
    }
    best.into_iter().map(|(_, path)| path).collect()
}

/// Red, green, blue, transparency for every pixel, the top row first.
struct Pixels {
    width: usize,
    height: usize,
    data: Vec<u8>,
}

impl Pixels {
    /// Without any information about transparency.
    fn is_empty(&self) -> bool {
        self.data.as_chunks::<4>().0.iter().all(|p| p[3] == 0)
    }

    fn solid(&self, x: usize, y: usize) -> bool {
        self.data[(y * self.width + x) * 4 + 3] > 0
    }
}

/// Takes the pixels out of a bitmap and frees it.
fn read_bitmap(bitmap: HBITMAP) -> Option<Pixels> {
    // SAFETY: the bitmap and the device context are released once, and the pixel
    // buffer has the size that the header promises.
    unsafe {
        let mut info = BITMAP::default();
        let header = size_of::<BITMAP>() as i32;
        GetObjectW(bitmap.into(), header, Some((&raw mut info).cast()));
        let (width, height) = (info.bmWidth.max(0) as usize, info.bmHeight.unsigned_abs() as usize);
        let mut data = vec![0u8; width * height * 4];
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
        let buffer = Some(data.as_mut_ptr().cast());
        let rows = GetDIBits(screen, bitmap, 0, height as u32, buffer, &mut format, DIB_RGB_COLORS);
        ReleaseDC(None, screen);
        let _ = DeleteObject(bitmap.into());
        if rows == 0 || data.is_empty() {
            return None;
        }
        // Blue comes first.
        data.as_chunks_mut::<4>().0.iter_mut().for_each(|pixel| pixel.swap(0, 2));
        Some(Pixels { width, height, data })
    }
}

/// The thumbnail that File Explorer shows. Needs COM on the current thread.
fn from_windows(path: &Path, side: u32) -> Option<ColorImage> {
    let size = SIZE { cx: side as i32, cy: side as i32 };
    // SAFETY: COM calls on live objects.
    let bitmap = unsafe {
        let item: IShellItemImageFactory =
            SHCreateItemFromParsingName(&HSTRING::from(path), None).ok()?;
        item.GetImage(size, SIIGBF_THUMBNAILONLY).ok()?
    };
    let mut pixels = read_bitmap(bitmap)?;
    if pixels.is_empty() {
        // Videos leave the transparency at zero.
        pixels.data.as_chunks_mut::<4>().0.iter_mut().for_each(|pixel| pixel[3] = 255);
    }
    Some(ColorImage::from_rgba_premultiplied([pixels.width, pixels.height], &pixels.data))
}

/// The largest size of old icons.
const OLD_ICON: i32 = 48;

/// The icon that File Explorer shows. `None` if that is only a blank page. Needs
/// COM on the current thread.
fn icon(of: &IconOf, pixels: i32) -> Option<ColorImage> {
    let item = match of {
        // SAFETY: plain COM call.
        IconOf::File(path, _) => match unsafe { SHCreateItemFromParsingName(&HSTRING::from(path.as_path()), None) } {
            Ok(item) => item,
            Err(_) => any_file(&path.extension()?.to_string_lossy())?,
        },
        IconOf::Type(ext) => any_file(ext)?,
    };
    // Compared in a small size, because Windows puts frames around small icons in
    // larger ones.
    static BLANK: OnceLock<Option<Vec<u8>>> = OnceLock::new();
    let blank = BLANK.get_or_init(|| Some(icon_pixels(&any_file("fastfiles-no-such-type")?, 32)?.data));
    if blank.is_some() && icon_pixels(&item, 32).map(|p| p.data) == *blank {
        return None;
    }
    let mut image = icon_pixels(&item, pixels)?;
    if pixels > OLD_ICON && is_framed(&image) {
        image = icon_pixels(&item, OLD_ICON)?;
    }
    // Unlike thumbnails, icons are not multiplied with their transparency.
    Some(ColorImage::from_rgba_unmultiplied([image.width, image.height], &image.data))
}

fn icon_pixels(item: &IShellItemImageFactory, pixels: i32) -> Option<Pixels> {
    // SAFETY: COM call on a live object.
    let bitmap = unsafe { item.GetImage(SIZE { cx: pixels, cy: pixels }, SIIGBF_ICONONLY) }.ok()?;
    read_bitmap(bitmap).filter(|p| !p.is_empty())
}

/// Stands for any file with this extension. No such file has to exist.
fn any_file(ext: &str) -> Option<IShellItemImageFactory> {
    let path = std::env::temp_dir().join(format!("x.{ext}"));
    // SAFETY: the list is freed once, after its last use.
    unsafe {
        let list = SHSimpleIDListFromPath(&HSTRING::from(path.as_path()));
        if list.is_null() {
            return None;
        }
        let item = SHCreateItemFromIDList(list);
        CoTaskMemFree(Some(list.cast_const().cast()));
        item.ok()
    }
}

/// Windows shows an icon that has only small sizes in the middle of a white frame:
/// a line around everything, and nothing between it and the icon.
fn is_framed(image: &Pixels) -> bool {
    let side = image.width;
    if side != image.height || side <= OLD_ICON as usize {
        return false;
    }
    let ring = |inset: usize| {
        let end = side - 1 - inset;
        let count = (inset..=end)
            .flat_map(|i| [(i, inset), (i, end), (inset, i), (end, i)])
            .filter(|&(x, y)| image.solid(x, y))
            .count();
        count as f32 / (4 * (end - inset + 1)) as f32
    };
    let between = ((side - OLD_ICON as usize) / 4).max(2);
    ring(0) > 0.8 && ring(between) == 0.0
}

/// Width and height, without decoding the image.
pub fn dimensions(path: &Path) -> Option<(u32, u32)> {
    let reader = ImageReader::open(winfs::long_path(path)).ok()?.with_guessed_format().ok()?;
    reader.into_dimensions().ok()
}

/// Width times height, without decoding the image.
pub fn pixel_count(path: &Path) -> Option<u64> {
    let (width, height) = dimensions(path)?;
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

fn decode(path: &Path, side: u32) -> Option<ColorImage> {
    let rgba = read_image(path, Some(side))?.into_rgba8();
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
        assert_eq!(decode(&good, MAX_SIDE).unwrap().resolution(), [256, 128]);
        assert!(decode(&bad, MAX_SIDE).is_none());
        assert!(decode(&dir.join("gone.png"), MAX_SIDE).is_none());

        // Windows can read a PNG too, which tests the other way without a video.
        let _com = Com::new();
        let image = from_windows(&good, MAX_SIDE).unwrap();
        assert_eq!(image.width(), 2 * image.height());
        let middle = image.pixels()[image.pixels().len() / 2 + image.width() / 2];
        assert!(middle.r() > 180 && middle.b() < 40 && middle.a() == 255, "{middle:?}");
        std::fs::write(dir.join("bad.mp4"), b"no video").unwrap();
        assert!(from_windows(&dir.join("bad.mp4"), MAX_SIDE).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An icon with these sizes. The right half is a see-through dark red.
    fn write_icon(path: &Path, sizes: &[u32]) {
        let mut head = vec![0, 0, 1, 0, sizes.len() as u8, 0];
        let mut images = Vec::new();
        for &side in sizes {
            let mut image = Vec::new();
            for n in [40, side, side * 2, 1 | 32 << 16, 0, 0, 0, 0, 0, 0] {
                image.extend(n.to_le_bytes());
            }
            for _ in 0..side {
                for x in 0..side {
                    image.extend(if x < side / 2 { [30, 200, 10, 255] } else { [20, 20, 90, 128] });
                }
            }
            image.extend(vec![0; (side.div_ceil(32) * 4 * side) as usize]);
            head.extend([side as u8, side as u8, 0, 0, 1, 0, 32, 0]);
            head.extend((image.len() as u32).to_le_bytes());
            head.extend((6 + 16 * sizes.len() as u32 + images.len() as u32).to_le_bytes());
            images.extend(image);
        }
        std::fs::write(path, [head, images].concat()).unwrap();
    }

    #[test]
    fn icons_of_windows() {
        let _com = Com::new();
        let dir = std::env::temp_dir().join(format!("fastfiles-icons-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let own = |name: &str, pixels| icon(&IconOf::File(dir.join(name), 1), pixels);

        // The see-through half is neither too bright nor too dark.
        write_icon(&dir.join("full.ico"), &[16, 32, 48, 256]);
        for pixels in [18, 27, 80, 120] {
            let image = own("full.ico", pixels).unwrap();
            assert_eq!(image.resolution(), [pixels as usize; 2]);
            let half = image.pixels()[(pixels / 2 * pixels + pixels * 3 / 4) as usize];
            let near = |value: u8, wanted: i32| (i32::from(value) - wanted).abs() <= 3;
            assert!(near(half.a(), 128) && near(half.r(), 45) && near(half.g(), 10), "{pixels}: {half:?}");
        }
        // Without a size of 256, Windows uses 48 and puts a frame around it.
        write_icon(&dir.join("small.ico"), &[16, 32, 48]);
        for pixels in [80, 120, 160, 256] {
            assert_eq!(own("small.ico", pixels).unwrap().resolution(), [48, 48], "{pixels}");
        }
        // Another file of the same type has another icon.
        assert_ne!(own("full.ico", 32).unwrap().pixels()[31].a(), 0);
        std::fs::write(dir.join("other.exe"), b"no program").unwrap();
        assert!(own("other.exe", 32).unwrap() != own("full.ico", 32).unwrap());

        // Windows knows text files on every PC, but not this type.
        assert!(icon(&IconOf::Type("txt".into()), 80).is_some());
        for pixels in [18, 80, 200] {
            assert!(icon(&IconOf::Type("unknown-type-4711".into()), pixels).is_none());
        }
        assert!(own("gone.unknown-type-4711", 32).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn finds_photos_in_folders() {
        let dir = std::env::temp_dir().join(format!("fastfiles-inside-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("a.png")).unwrap();
        for name in ["notes.txt", "x.ico"] {
            std::fs::write(dir.join(name), b"?").unwrap();
        }
        let inside = || load(&Key::Inside(dir.clone(), 1));
        assert!(photos_in(&dir).is_empty() && inside().is_none());
        // The first one is damaged, so the second one is used.
        std::fs::write(dir.join("b.jpg"), b"?").unwrap();
        image::RgbImage::from_pixel(40, 20, image::Rgb([9, 9, 9])).save(dir.join("C.png")).unwrap();
        assert_eq!(inside().unwrap().resolution(), [40, 20]);
        assert!(load(&Key::Inside(dir.join("gone"), 1)).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn shortcuts_have_their_own_threads() {
        let lane = |name: &str| Key::Icon(IconOf::File(name.into(), 1), 32).lane();
        assert_eq!(LANES[lane("a.LNK")].0, "shortcut");
        assert_eq!(LANES[lane("a.exe")].0, "file icon");
        assert_eq!(LANES[Key::Icon(IconOf::Type("txt".into()), 32).lane()].0, "type icon");
    }
}

//! The SVG icons, embedded in the exe.
//!
//! Each one is drawn for exactly the number of screen pixels it will cover, so
//! it stays sharp at every size and display scale.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use eframe::egui::{
    self, Color32, ColorImage, Id, Rect, TextureHandle, TextureOptions, Ui, pos2, vec2,
};
use resvg::tiny_skia::{Pixmap, Transform};
use resvg::usvg;

use crate::sequence::is_image_extension;
use crate::winfs::path_key;

macro_rules! icons {
    ($($name:ident $file:literal)*) => {
        #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
        pub enum Icon { $($name),* }

        impl Icon {
            #[cfg(test)]
            const ALL: &[Icon] = &[$(Icon::$name),*];

            /// The drawing, and the version of it with fewer details for small sizes.
            fn sources(self) -> (&'static [u8], &'static [u8]) {
                match self {
                    $(Icon::$name => (
                        include_bytes!(concat!("../assets/icons/svg/", $file, ".svg")),
                        include_bytes!(concat!("../assets/icons/svg_small/", $file, ".svg")),
                    )),*
                }
            }
        }
    };
}

icons! {
    Cloud "cloud"
    CloudNas "cloud_nas"
    Computer "computer"
    Desktop "desktop"
    Documents "documents"
    Downloads "downloads"
    Drive "drive"
    DriveSystem "drive_system"
    DriveUsb "drive_usb"
    File "file"
    File3d "file_3d"
    FileAudio "file_audio"
    FileCode "file_code"
    FileExe "file_exe"
    FileImage "file_image"
    FileVideo "file_video"
    FileZip "file_zip"
    Folder "folder"
    FolderGames "folder_games"
    FolderNetwork "folder_network"
    FolderYellow "folder_yellow"
    Gallery "gallery"
    Home "home"
    ImageSequence "image_sequence"
    Linux "linux"
    Music "music"
    NasServer "nas_server"
    Network "network"
    Pictures "pictures"
    RecycleBin "recycle_bin"
    Router "router"
    Speaker "speaker"
    ThisPc "this_pc"
    Tv "tv"
    Videos "videos"
}

/// Up to this many pixels the simpler drawing is easier to recognize.
const SMALL: u32 = 24;
/// Sizes that are no longer in use are dropped above this many cached images.
const CACHED: usize = 400;

/// What is drawn: an icon, or the part of a folder behind or in front of a photo.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Drawing {
    Whole(Icon),
    Back(Icon),
    Front(Icon),
}

#[derive(Default)]
struct Store {
    textures: HashMap<(Drawing, u32), TextureHandle>,
    /// Folders that Windows gives a meaning, such as Downloads.
    known: HashMap<String, Icon>,
    yellow: bool,
}

fn store(ctx: &egui::Context) -> Arc<Mutex<Store>> {
    ctx.data_mut(|d| d.get_temp_mut_or_default::<Arc<Mutex<Store>>>(Id::NULL).clone())
}

pub fn set_yellow_folders(ctx: &egui::Context, yellow: bool) {
    store(ctx).lock().unwrap().yellow = yellow;
}

pub fn set_known_folders(ctx: &egui::Context, known: HashMap<String, Icon>) {
    store(ctx).lock().unwrap().known = known;
}

fn draw(icon: Icon, pixels: u32) -> ColorImage {
    let (full, small) = icon.sources();
    rasterize(if pixels <= SMALL { small } else { full }, pixels)
}

/// The front of the drawings of a folder starts with this.
const FRONT: &str = r#"<path d="M8.500 22h47"#;

/// Cuts a folder in two, with a lower front so that more of the photo is visible.
fn folder_part(folder: Icon, front: bool) -> String {
    let whole = std::str::from_utf8(folder.sources().0).expect("broken icon");
    let (back, rest) = whole.split_once(FRONT).expect("a folder without a front");
    if !front {
        return format!("{back}</svg>");
    }
    let colors = back.split("<path").next().unwrap_or_default();
    let rest = rest.trim_end().trim_end_matches("</svg>");
    format!(r#"{colors}<g transform="translate(0 56) scale(1 .7) translate(0 -56)">{FRONT}{rest}</g></svg>"#)
}

pub fn rasterize(source: &[u8], pixels: u32) -> ColorImage {
    let tree = usvg::Tree::from_data(source, &usvg::Options::default(), &usvg::Resolvers::default()).expect("broken icon");
    let mut image = Pixmap::new(pixels, pixels).expect("icon without a size");
    let scale = pixels as f32 / tree.size().width();
    resvg::render(&tree, Transform::from_scale(scale, scale), &mut image.as_mut());
    ColorImage::from_rgba_premultiplied([pixels as usize; 2], image.data())
}

/// The square in the middle of `rect`, and its side in screen pixels. It starts on a
/// whole pixel, or every edge would get blurred.
pub fn pixel_square(ui: &Ui, rect: Rect) -> (Rect, u32) {
    let scale = ui.ctx().pixels_per_point();
    let pixels = (rect.width().min(rect.height()) * scale).round().clamp(1.0, 1024.0);
    let side = pixels / scale;
    let min = rect.center() - vec2(side, side) / 2.0;
    let min = pos2((min.x * scale).round() / scale, (min.y * scale).round() / scale);
    (Rect::from_min_size(min, vec2(side, side)), pixels as u32)
}

pub const WHOLE: Rect = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));

/// Paints an icon in the middle of `rect`. `opacity` below 1 is for things that are offline.
pub fn paint(ui: &Ui, rect: Rect, icon: Icon, opacity: f32) {
    paint_drawing(ui, rect, Drawing::Whole(icon), opacity);
}

fn paint_drawing(ui: &Ui, rect: Rect, drawing: Drawing, opacity: f32) {
    let ctx = ui.ctx();
    let (rect, pixels) = pixel_square(ui, rect);
    let store = store(ctx);
    let mut store = store.lock().unwrap();
    let color = |icon| if icon == Icon::Folder && store.yellow { Icon::FolderYellow } else { icon };
    let drawing = match drawing {
        Drawing::Whole(icon) => Drawing::Whole(color(icon)),
        Drawing::Back(icon) => Drawing::Back(color(icon)),
        Drawing::Front(icon) => Drawing::Front(color(icon)),
    };
    if store.textures.len() > CACHED {
        store.textures.clear();
    }
    let texture = store.textures.entry((drawing, pixels)).or_insert_with(|| {
        let image = match drawing {
            Drawing::Whole(icon) => draw(icon, pixels),
            Drawing::Back(icon) => rasterize(folder_part(icon, false).as_bytes(), pixels),
            Drawing::Front(icon) => rasterize(folder_part(icon, true).as_bytes(), pixels),
        };
        ctx.load_texture("icon", image, TextureOptions::LINEAR)
    });
    ui.painter().image(texture.id(), rect, WHOLE, Color32::WHITE.gamma_multiply(opacity));
}

/// A folder with a photo that looks out of it.
pub fn paint_folder(ui: &Ui, rect: Rect, photo: &TextureHandle, opacity: f32) {
    paint_drawing(ui, rect, Drawing::Back(Icon::Folder), opacity);
    let (square, _) = pixel_square(ui, rect);
    // The drawing is 64 units wide.
    let unit = square.width() / 64.0;
    let place = |x: f32, y: f32| square.min + vec2(x, y) * unit;
    let card = Rect::from_min_max(place(7.0, 11.0), place(57.0, 44.0));
    let picture = card.shrink(1.3 * unit);
    let tint = Color32::WHITE.gamma_multiply(opacity);
    ui.painter().rect_filled(card, 2.5 * unit, tint);
    // Fill the card and cut off what does not fit, more at the bottom than on top.
    let (have, want) = (photo.resolution_vec2(), picture.size());
    let shown = want / (want.x / have.x).max(want.y / have.y) / have;
    let min = pos2((1.0 - shown.x) / 2.0, (1.0 - shown.y) / 4.0);
    egui::Image::from_texture(photo)
        .uv(Rect::from_min_size(min, shown))
        .corner_radius(1.5 * unit)
        .tint(tint)
        .paint_at(ui, picture);
    paint_drawing(ui, rect, Drawing::Front(Icon::Folder), opacity);
}

/// The icon for a folder: its own for Downloads and the like, else the default one.
pub fn folder(ui: &Ui, path: &Path) -> Icon {
    if path.file_name().is_some_and(|name| name.eq_ignore_ascii_case("$Recycle.Bin")) {
        return Icon::RecycleBin;
    }
    let store = store(ui.ctx());
    let store = store.lock().unwrap();
    store.known.get(&path_key(path)).copied().unwrap_or(Icon::Folder)
}

pub fn file(ext_lower: &str, sequence: bool) -> Icon {
    if sequence {
        return Icon::ImageSequence;
    }
    if is_image_extension(ext_lower) {
        return Icon::FileImage;
    }
    match ext_lower {
        "ico" | "svg" | "heic" | "heif" | "avif" | "jfif" | "psb" | "cr2" | "cr3" | "nef" | "arw"
        | "dng" | "orf" | "rw2" | "raf" | "ai" | "xcf" | "kra" => Icon::FileImage,
        e if is_video_extension(e) => Icon::FileVideo,
        "wav" | "mp3" | "flac" | "ogg" | "oga" | "m4a" | "aac" | "wma" | "opus" | "aif" | "aiff"
        | "mid" | "midi" => Icon::FileAudio,
        "zip" | "7z" | "rar" | "gz" | "tar" | "xz" | "bz2" | "zst" | "cab" | "iso" | "tgz" => {
            Icon::FileZip
        }
        "exe" | "msi" | "msix" | "appx" | "bat" | "cmd" | "com" | "scr" => Icon::FileExe,
        e if is_blend_backup(e) => Icon::File3d,
        "blend" | "obj" | "fbx" | "stl" | "gltf" | "glb" | "3mf" | "step" | "stp" | "usd" | "usda"
        | "usdc" | "usdz" | "abc" | "dae" | "ply" | "3ds" | "max" | "c4d" | "ma" | "mb" => Icon::File3d,
        "rs" | "py" | "js" | "mjs" | "ts" | "tsx" | "jsx" | "c" | "h" | "cpp" | "hpp" | "cc" | "cs"
        | "java" | "kt" | "go" | "rb" | "php" | "swift" | "lua" | "sh" | "ps1" | "psm1" | "sql"
        | "html" | "htm" | "css" | "scss" | "json" | "xml" | "yaml" | "yml" | "toml" | "vue"
        | "wgsl" | "glsl" | "hlsl" => Icon::FileCode,
        _ => Icon::File,
    }
}

/// "blend1", "blend2" and so on, which Blender keeps when it saves.
pub fn is_blend_backup(ext_lower: &str) -> bool {
    ext_lower.strip_prefix("blend").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

pub fn is_video_extension(ext_lower: &str) -> bool {
    matches!(
        ext_lower,
        "mp4" | "mov" | "mkv" | "avi" | "webm" | "wmv" | "m4v" | "mpg" | "mpeg" | "mts" | "m2ts"
            | "3gp" | "flv" | "ogv" | "mxf"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_draws_at_every_size() {
        for &icon in Icon::ALL {
            for pixels in [16, 18, 24, 27, 36, 72, 200] {
                let image = draw(icon, pixels);
                let solid = image.pixels().iter().filter(|p| p.a() > 200).count();
                let share = solid as f32 / image.pixels().len() as f32;
                assert!(share > 0.15, "{icon:?} at {pixels} px is almost empty: {share}");
            }
        }
    }

    #[test]
    fn folders_can_be_cut_in_two() {
        for folder in [Icon::Folder, Icon::FolderYellow] {
            let solid = |front| {
                let image = rasterize(folder_part(folder, front).as_bytes(), 64);
                let row = |y: usize| image.pixels()[y * 64..][..64].iter().filter(|p| p.a() > 200).count();
                [row(20), row(45)]
            };
            assert!(solid(false)[0] > 50 && solid(true)[0] == 0 && solid(true)[1] > 50);
        }
    }

    #[test]
    fn file_types() {
        assert!(is_blend_backup("blend1") && is_blend_backup("blend12"));
        assert!(!is_blend_backup("blend") && !is_blend_backup("blender"));
        assert_eq!(file("png", false), Icon::FileImage);
        assert_eq!(file("png", true), Icon::ImageSequence);
        assert_eq!(file("mkv", false), Icon::FileVideo);
        assert_eq!(file("blend", false), Icon::File3d);
        assert_eq!(file("", false), Icon::File);
    }
}

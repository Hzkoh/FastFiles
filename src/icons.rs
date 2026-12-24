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

#[derive(Default)]
struct Store {
    textures: HashMap<(Icon, u32), TextureHandle>,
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

pub fn rasterize(source: &[u8], pixels: u32) -> ColorImage {
    let tree = usvg::Tree::from_data(source, &usvg::Options::default(), &usvg::Resolvers::default()).expect("broken icon");
    let mut image = Pixmap::new(pixels, pixels).expect("icon without a size");
    let scale = pixels as f32 / tree.size().width();
    resvg::render(&tree, Transform::from_scale(scale, scale), &mut image.as_mut());
    ColorImage::from_rgba_premultiplied([pixels as usize; 2], image.data())
}

/// Paints an icon in the middle of `rect`. `opacity` below 1 is for things that are offline.
pub fn paint(ui: &Ui, rect: Rect, icon: Icon, opacity: f32) {
    let ctx = ui.ctx();
    let scale = ctx.pixels_per_point();
    let pixels = (rect.width().min(rect.height()) * scale).round().clamp(1.0, 1024.0);
    let store = store(ctx);
    let mut store = store.lock().unwrap();
    let icon = if icon == Icon::Folder && store.yellow { Icon::FolderYellow } else { icon };
    if store.textures.len() > CACHED {
        store.textures.clear();
    }
    let texture = store
        .textures
        .entry((icon, pixels as u32))
        .or_insert_with(|| ctx.load_texture("icon", draw(icon, pixels as u32), TextureOptions::LINEAR));
    // Start on a whole pixel, or every edge gets blurred.
    let side = pixels / scale;
    let min = rect.center() - vec2(side, side) / 2.0;
    let min = pos2((min.x * scale).round() / scale, (min.y * scale).round() / scale);
    let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
    let tint = Color32::WHITE.gamma_multiply(opacity);
    ui.painter().image(texture.id(), Rect::from_min_size(min, vec2(side, side)), uv, tint);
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
        "blend" | "obj" | "fbx" | "stl" | "gltf" | "glb" | "3mf" | "step" | "stp" | "usd" | "usda"
        | "usdc" | "usdz" | "abc" | "dae" | "ply" | "3ds" | "max" | "c4d" | "ma" | "mb" => Icon::File3d,
        "rs" | "py" | "js" | "mjs" | "ts" | "tsx" | "jsx" | "c" | "h" | "cpp" | "hpp" | "cc" | "cs"
        | "java" | "kt" | "go" | "rb" | "php" | "swift" | "lua" | "sh" | "ps1" | "psm1" | "sql"
        | "html" | "htm" | "css" | "scss" | "json" | "xml" | "yaml" | "yml" | "toml" | "vue"
        | "wgsl" | "glsl" | "hlsl" => Icon::FileCode,
        _ => Icon::File,
    }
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
    fn file_types() {
        assert_eq!(file("png", false), Icon::FileImage);
        assert_eq!(file("png", true), Icon::ImageSequence);
        assert_eq!(file("mkv", false), Icon::FileVideo);
        assert_eq!(file("blend", false), Icon::File3d);
        assert_eq!(file("", false), Icon::File);
    }
}

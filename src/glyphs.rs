//! The white line icons of toolbar and menus. They are tinted while painting, so
//! one image serves for normal, hovered and disabled.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use eframe::egui::{
    self, Color32, ColorImage, Id, Pos2, Rect, TextureHandle, TextureOptions, Ui, pos2, vec2,
};

use crate::icons;

macro_rules! glyphs {
    ($($name:ident $file:literal)*) => {
        #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
        pub enum Glyph { $($name),* }

        impl Glyph {
            #[cfg(test)]
            const ALL: &[Glyph] = &[$(Glyph::$name),*];

            fn source(self) -> &'static [u8] {
                match self {
                    $(Glyph::$name => include_bytes!(concat!("../assets/icons/toolbar/", $file, ".svg"))),*
                }
            }
        }
    };
}

glyphs! {
    Back "back"
    ChevronDown "chevron_down"
    ChevronLeft "chevron_left"
    ChevronRight "chevron_right"
    Clock "clock"
    CloseTab "close_tab"
    Copy "copy"
    CopyPath "copy_path"
    Cut "cut"
    Delete "delete"
    Details "details"
    Filter "filter"
    Forward "forward"
    FullScreen "full_screen"
    Grid "grid"
    List "list"
    More "more"
    New "new"
    NewTab "new_tab"
    NewWindow "new_window"
    Open "open"
    Paste "paste"
    Pause "pause"
    Pin "pin"
    Play "play"
    Properties "properties"
    Refresh "refresh"
    Rename "rename"
    Rotate "rotate"
    Search "search"
    Sequence "sequence"
    Settings "settings"
    Share "share"
    Sort "sort"
    Star "star"
    Stop "stop"
    Terminal "terminal"
    Up "up"
    View "view"
    ZoomIn "zoom_in"
    ZoomOut "zoom_out"
}

type Images = Arc<Mutex<HashMap<(u32, u32), TextureHandle>>>;

fn draw_image(ui: &Ui, center: Pos2, size: f32, key: u32, tint: Color32, load: impl FnOnce(u32) -> ColorImage) {
    let ctx = ui.ctx();
    let scale = ctx.pixels_per_point();
    let pixels = (size * scale).round().max(1.0);
    let images = ctx.data_mut(|d| d.get_temp_mut_or_default::<Images>(Id::NULL).clone());
    let mut images = images.lock().unwrap();
    let texture = images
        .entry((key, pixels as u32))
        .or_insert_with(|| ctx.load_texture("glyph", load(pixels as u32), TextureOptions::LINEAR));
    // Start on a whole pixel, or every line gets blurred.
    let side = pixels / scale;
    let min = center - vec2(side, side) / 2.0;
    let min = pos2((min.x * scale).round() / scale, (min.y * scale).round() / scale);
    let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
    ui.painter().image(texture.id(), Rect::from_min_size(min, vec2(side, side)), uv, tint);
}

pub fn paint(ui: &Ui, center: Pos2, size: f32, glyph: Glyph, color: Color32) {
    draw_image(ui, center, size, glyph as u32, color, |pixels| icons::rasterize(glyph.source(), pixels));
}

/// The lightning bolt of FastFiles, from the same file as the icon of the exe.
pub fn app_icon(ui: &Ui, center: Pos2, size: f32) {
    draw_image(ui, center, size, u32::MAX, Color32::WHITE, |pixels| {
        const FILE: &[u8] = include_bytes!("../assets/fastfiles_bolt.ico");
        let number = |at: usize| u32::from_le_bytes(FILE[at..at + 4].try_into().unwrap()) as usize;
        // Every size is a PNG of its own. Take the first that is big enough.
        let entries = (0..FILE[4] as usize).map(|i| 6 + 16 * i);
        let width = |entry: usize| if FILE[entry] == 0 { 256 } else { FILE[entry] as u32 };
        let mut entries: Vec<usize> = entries.collect();
        entries.sort_by_key(|&e| (width(e) < pixels, width(e).abs_diff(pixels)));
        let (length, start) = (number(entries[0] + 8), number(entries[0] + 12));
        let image = image::load_from_memory(&FILE[start..start + length]).expect("broken icon").into_rgba8();
        ColorImage::from_rgba_unmultiplied([image.width() as usize, image.height() as usize], &image)
    });
}

/// The three states every button has.
pub fn tint(enabled: bool, hovered: bool) -> Color32 {
    match (enabled, hovered) {
        (false, _) => crate::theme::OFF,
        (_, false) => crate::theme::ICON,
        (_, true) => egui::Color32::WHITE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_glyph_is_white_and_not_empty() {
        for &glyph in Glyph::ALL {
            for pixels in [12, 18, 27, 36] {
                let image = icons::rasterize(glyph.source(), pixels);
                let solid = image.pixels().iter().filter(|p| p.a() > 100).collect::<Vec<_>>();
                assert!(solid.len() > 3, "{glyph:?} at {pixels} px is empty");
                // Premultiplied white: all channels equal the opacity.
                assert!(solid.iter().all(|p| p.r() == p.a() && p.g() == p.a()), "{glyph:?} is not white");
            }
        }
    }
}

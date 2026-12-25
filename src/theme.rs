//! Dark colors, fonts and small shared drawing helpers.

use std::sync::atomic::{AtomicBool, Ordering};

use eframe::egui::{
    self, Color32, FontData, FontDefinitions, FontFamily, Painter, Pos2, Rect, RectAlign, Response,
    Shape, Stroke, Theme, vec2,
};

pub const TEXT: Color32 = Color32::from_rgb(222, 225, 230);
pub const WEAK: Color32 = Color32::from_rgb(142, 149, 160);
/// Icons that are not under the mouse.
pub const ICON: Color32 = Color32::from_rgb(200, 204, 214);
/// Text and icons that cannot be used now.
pub const OFF: Color32 = Color32::from_rgb(84, 89, 102);
pub const WARN: Color32 = Color32::from_rgb(240, 178, 84);
pub const SELECTED: Color32 = Color32::from_rgb(0x32, 0x2B, 0x63);
/// Around selected tiles and the field that has the keyboard.
pub const OUTLINE: Color32 = Color32::from_rgb(0x7A, 0x62, 0xFF);
/// Text and icons on `SELECTED`.
pub const LIGHT: Color32 = Color32::from_rgb(0xCD, 0xC5, 0xFF);
/// The close button of the window, like in the rest of Windows.
pub const CLOSE: Color32 = Color32::from_rgb(0xC4, 0x2B, 0x1C);
/// Free space bars and main buttons.
pub const PURPLE: Color32 = Color32::from_rgb(0x5A, 0x3D, 0xF5);
pub const PURPLE_HOVER: Color32 = Color32::from_rgb(0x6C, 0x51, 0xFA);
pub const RED: Color32 = Color32::from_rgb(232, 72, 85);

/// The colors of everything that lies behind text and files.
pub struct Colors {
    pub background: Color32,
    pub panel: Color32,
    pub field: Color32,
    pub line: Color32,
    pub hover: Color32,
    pub title: Color32,
    /// The tab in front.
    pub tab: Color32,
    pub tab_hover: Color32,
    /// Sidebar and status bar.
    pub side: Color32,
    /// Buttons under the mouse.
    pub raised: Color32,
    pub menu: Color32,
    /// Lines inside menus and toolbars.
    pub edge: Color32,
}

const GRAY: Colors = Colors {
    background: Color32::from_rgb(0x17, 0x18, 0x1D),
    panel: Color32::from_rgb(0x1F, 0x21, 0x29),
    field: Color32::from_rgb(0x14, 0x15, 0x1A),
    line: Color32::from_rgb(0x2C, 0x2F, 0x3A),
    hover: Color32::from_rgb(0x26, 0x28, 0x32),
    title: Color32::from_rgb(0x10, 0x11, 0x16),
    tab: Color32::from_rgb(0x1F, 0x21, 0x29),
    tab_hover: Color32::from_rgb(0x18, 0x1A, 0x20),
    side: Color32::from_rgb(0x1B, 0x1C, 0x22),
    raised: Color32::from_rgb(0x2C, 0x2F, 0x3A),
    menu: Color32::from_rgb(0x23, 0x25, 0x2E),
    edge: Color32::from_rgb(0x34, 0x37, 0x44),
};

/// For OLED screens, which turn black pixels off.
const DEEP: Colors = Colors {
    background: Color32::BLACK,
    panel: Color32::BLACK,
    field: Color32::BLACK,
    line: Color32::from_rgb(0x1E, 0x20, 0x28),
    hover: Color32::from_rgb(0x16, 0x17, 0x1E),
    title: Color32::BLACK,
    tab: Color32::from_rgb(0x1A, 0x1B, 0x23),
    tab_hover: Color32::from_rgb(0x0E, 0x0F, 0x14),
    side: Color32::BLACK,
    raised: Color32::from_rgb(0x24, 0x26, 0x30),
    menu: Color32::from_rgb(0x0C, 0x0D, 0x11),
    edge: Color32::from_rgb(0x2A, 0x2C, 0x37),
};

static BLACK: AtomicBool = AtomicBool::new(false);

pub fn colors() -> &'static Colors {
    if BLACK.load(Ordering::Relaxed) { &DEEP } else { &GRAY }
}

/// Seconds.
pub const TOOLTIP_DELAY: f32 = 0.7;

/// Switches between dark gray and real black.
pub fn set_black(ctx: &egui::Context, black: bool) {
    BLACK.store(black, Ordering::Relaxed);
    let Colors { panel, menu, edge, field, line, hover, .. } = *colors();
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = panel;
    visuals.window_fill = menu;
    visuals.window_stroke = Stroke::new(1.0, edge);
    visuals.menu_corner_radius = egui::CornerRadius::same(10);
    visuals.window_corner_radius = egui::CornerRadius::same(12);
    visuals.extreme_bg_color = field;
    visuals.override_text_color = Some(TEXT);
    visuals.weak_text_color = Some(WEAK);
    visuals.selection.bg_fill = SELECTED;
    visuals.selection.stroke = Stroke::new(1.0, OUTLINE);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, line);
    visuals.widgets.inactive.weak_bg_fill = panel;
    visuals.widgets.hovered.weak_bg_fill = hover;
    visuals.widgets.hovered.bg_stroke = Stroke::NONE;
    visuals.widgets.active.weak_bg_fill = SELECTED;
    ctx.set_visuals_of(Theme::Dark, visuals);
}

pub fn apply(ctx: &egui::Context) {
    ctx.set_theme(egui::ThemePreference::Dark);
    set_black(ctx, false);
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = vec2(6.0, 4.0);
        style.spacing.button_padding = vec2(8.0, 4.0);
        style.spacing.menu_margin = egui::Margin::same(6);
        style.interaction.selectable_labels = false;
        // Every tooltip waits, also when moving from one item to the next.
        style.interaction.tooltip_delay = TOOLTIP_DELAY;
        style.interaction.tooltip_grace_time = 0.0;
    });

    let mut fonts = FontDefinitions::default();
    let windows = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    if let Ok(bytes) = std::fs::read(format!(r"{windows}\Fonts\segoeui.ttf")) {
        fonts.font_data.insert("segoe".into(), FontData::from_owned(bytes).into());
        fonts.families.entry(FontFamily::Proportional).or_default().insert(0, "segoe".into());
    }
    let mut bold_fonts = fonts.families[&FontFamily::Proportional].clone();
    if let Ok(bytes) = std::fs::read(format!(r"{windows}\Fonts\seguisb.ttf")) {
        fonts.font_data.insert("segoe bold".into(), FontData::from_owned(bytes).into());
        bold_fonts.insert(0, "segoe bold".into());
    }
    fonts.families.insert(bold(), bold_fonts);
    ctx.set_fonts(fonts);
}

/// The half bold version of the normal font.
pub fn bold() -> FontFamily {
    FontFamily::Name("bold".into())
}

pub fn row_background(ui: &egui::Ui, rect: Rect, selected: bool, hovered: bool) {
    if selected || hovered {
        ui.painter().rect_filled(rect, 6.0, if selected { SELECTED } else { colors().hover });
    }
}

pub fn arrow(painter: &Painter, center: Pos2, open: bool) {
    let points = if open {
        [vec2(-4.0, -2.0), vec2(0.0, 2.5), vec2(4.0, -2.0)]
    } else {
        [vec2(-2.0, -4.0), vec2(2.5, 0.0), vec2(-2.0, 4.0)]
    };
    painter.add(Shape::line(points.map(|v| center + v).to_vec(), Stroke::new(1.5, WEAK)));
}

/// A tooltip to the right of a sidebar row, so it never covers the next one.
pub fn tooltip_right(response: &Response, text: &str) {
    let mut tooltip = egui::Tooltip::for_enabled(response);
    tooltip.popup = tooltip
        .popup
        .align(RectAlign::RIGHT)
        .align_alternatives(&[RectAlign::RIGHT_START, RectAlign::RIGHT_END])
        .gap(8.0);
    tooltip.show(|ui| ui.label(text));
}

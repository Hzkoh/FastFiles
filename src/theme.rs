//! Dark colors, fonts and small shared drawing helpers.

use eframe::egui::{
    self, Color32, FontData, FontDefinitions, FontFamily, Painter, Pos2, Rect, RectAlign, Response,
    Shape, Stroke, Theme, vec2,
};

pub const TEXT: Color32 = Color32::from_rgb(222, 225, 230);
pub const WEAK: Color32 = Color32::from_rgb(142, 149, 160);
pub const ACCENT: Color32 = Color32::from_rgb(88, 156, 255);
pub const WARN: Color32 = Color32::from_rgb(240, 178, 84);
pub const BACKGROUND: Color32 = Color32::from_rgb(24, 26, 30);
pub const PANEL: Color32 = Color32::from_rgb(31, 33, 38);
pub const FIELD: Color32 = Color32::from_rgb(18, 19, 23);
pub const LINE: Color32 = Color32::from_rgb(48, 51, 58);
pub const HOVER: Color32 = Color32::from_rgb(42, 45, 52);
const SELECTED: Color32 = Color32::from_rgb(38, 66, 108);
/// Free space bars and main buttons.
pub const PURPLE: Color32 = Color32::from_rgb(0x5A, 0x3D, 0xF5);
pub const RED: Color32 = Color32::from_rgb(232, 72, 85);

/// Seconds.
pub const TOOLTIP_DELAY: f32 = 0.7;

pub fn apply(ctx: &egui::Context) {
    ctx.set_theme(egui::ThemePreference::Dark);
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = PANEL;
    visuals.window_fill = PANEL;
    visuals.window_stroke = Stroke::new(1.0, LINE);
    visuals.extreme_bg_color = FIELD;
    visuals.override_text_color = Some(TEXT);
    visuals.weak_text_color = Some(WEAK);
    visuals.selection.bg_fill = SELECTED;
    visuals.selection.stroke = Stroke::new(1.0, ACCENT);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, LINE);
    visuals.widgets.inactive.weak_bg_fill = PANEL;
    visuals.widgets.hovered.weak_bg_fill = HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::NONE;
    visuals.widgets.active.weak_bg_fill = SELECTED;
    ctx.set_visuals_of(Theme::Dark, visuals);
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = vec2(6.0, 4.0);
        style.spacing.button_padding = vec2(8.0, 4.0);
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
        ctx.set_fonts(fonts);
    }
}

pub fn row_background(ui: &egui::Ui, rect: Rect, selected: bool, hovered: bool) {
    if selected || hovered {
        ui.painter().rect_filled(rect, 4.0, if selected { SELECTED } else { HOVER });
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

//! Shared desktop chrome for The Clerk and its installer. Document pages,
//! thumbnails and exports get their own source pixels, never UI colors.

use eframe::egui::{self, vec2, Color32, FontId, Stroke, TextStyle};

// The Clerk's five approved swatches. Keep these exact.
pub const FOREST: Color32 = Color32::from_rgb(0x20, 0x45, 0x2F);
pub const SAGE: Color32 = Color32::from_rgb(0xD5, 0xDD, 0xCA);
pub const IVORY: Color32 = Color32::from_rgb(0xF7, 0xF4, 0xEF);
pub const STONE: Color32 = Color32::from_rgb(0xE2, 0xDF, 0xDA);
pub const CHARCOAL: Color32 = Color32::from_rgb(0x20, 0x24, 0x20);

// Separate subtle separators from borders essential for finding controls.
pub const SURFACE: Color32 = Color32::from_rgb(0xFB, 0xF8, 0xF3);
pub const HOVER: Color32 = Color32::from_rgb(0xEF, 0xEE, 0xE6);
pub const LINE: Color32 = Color32::from_rgb(0xDB, 0xD7, 0xCF);
pub const CONTROL_BORDER: Color32 = Color32::from_rgb(0x8A, 0x8D, 0x80);
pub const MUTED: Color32 = Color32::from_rgb(0x50, 0x5A, 0x50);
pub const DISABLED: Color32 = Color32::from_rgb(0xEA, 0xE7, 0xDE);
pub const FOREST_HOVER: Color32 = Color32::from_rgb(0x2C, 0x55, 0x3D);
pub const FOREST_ACTIVE: Color32 = Color32::from_rgb(0x17, 0x35, 0x24);
pub const ERROR: Color32 = Color32::from_rgb(0xA0, 0x29, 0x1E);
pub const ERROR_FILL: Color32 = Color32::from_rgb(0xFF, 0xF1, 0xF1);
pub const WARNING: Color32 = Color32::from_rgb(0x75, 0x47, 0x06);
pub const WARNING_FILL: Color32 = Color32::from_rgb(0xFF, 0xF1, 0xD8);
pub const SUCCESS: Color32 = FOREST;

/// Configure app controls only. Pin the approved light palette so a dark host
/// preference does not switch to an unrelated default theme.
pub fn install(ctx: &egui::Context) {
    crate::ui_font::configure_inter(ctx);
    ctx.set_theme(egui::Theme::Light);
    let mut visuals = egui::Visuals::light();
    visuals.override_text_color = Some(CHARCOAL);
    visuals.panel_fill = IVORY;
    visuals.window_fill = SURFACE;
    visuals.window_stroke = Stroke::new(1.0_f32, LINE);
    visuals.window_corner_radius = 10.into();
    visuals.menu_corner_radius = 8.into();
    visuals.extreme_bg_color = SURFACE;
    visuals.faint_bg_color = HOVER;
    visuals.code_bg_color = HOVER;
    visuals.hyperlink_color = FOREST;
    visuals.warn_fg_color = WARNING;
    visuals.error_fg_color = ERROR;
    visuals.text_cursor.stroke = Stroke::new(2.0_f32, FOREST);
    visuals.interact_cursor = Some(egui::CursorIcon::PointingHand);
    visuals.selection = egui::style::Selection {
        bg_fill: SAGE,
        stroke: Stroke::new(1.0_f32, FOREST),
    };
    let widgets = &mut visuals.widgets;
    widgets.noninteractive.bg_fill = IVORY;
    widgets.noninteractive.weak_bg_fill = IVORY;
    widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, LINE);
    widgets.noninteractive.fg_stroke.color = CHARCOAL;
    for (widget, fill, border, width) in [
        (&mut widgets.inactive, SURFACE, CONTROL_BORDER, 1.0_f32),
        (&mut widgets.hovered, HOVER, FOREST, 1.0),
        (&mut widgets.active, SAGE, FOREST, 1.5),
        (&mut widgets.open, SAGE, FOREST, 1.5),
    ] {
        widget.bg_fill = fill;
        widget.weak_bg_fill = fill;
        widget.bg_stroke = Stroke::new(width, border);
        widget.fg_stroke.color = CHARCOAL;
        widget.corner_radius = 6.into();
        widget.expansion = 0.0;
    }
    ctx.set_visuals(visuals);
    ctx.style_mut(|style| {
        style.spacing.button_padding = vec2(10.0, 6.0);
        style.spacing.item_spacing = vec2(8.0, 6.0);
        for (role, size) in [
            (TextStyle::Small, 13.0),
            (TextStyle::Body, 14.0),
            (TextStyle::Button, 14.0),
        ] {
            style.text_styles.insert(role, FontId::proportional(size));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contrast(first: Color32, second: Color32) -> f64 {
        let luminance = |color: Color32| {
            fn linear(channel: u8) -> f64 {
                let value = f64::from(channel) / 255.0;
                if value <= 0.04045 {
                    value / 12.92
                } else {
                    ((value + 0.055) / 1.055).powf(2.4)
                }
            }
            0.2126 * linear(color.r()) + 0.7152 * linear(color.g()) + 0.0722 * linear(color.b())
        };
        let a = luminance(first);
        let b = luminance(second);
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn text_and_control_states_keep_usable_contrast() {
        for background in [IVORY, SURFACE, HOVER, SAGE, STONE] {
            for ink in [CHARCOAL, MUTED, FOREST, ERROR, WARNING] {
                assert!(
                    contrast(ink, background) >= 4.5,
                    "{ink:?} on {background:?}"
                );
            }
        }
        for background in [FOREST, FOREST_HOVER, FOREST_ACTIVE] {
            assert!(contrast(Color32::WHITE, background) >= 4.5);
        }
        assert!(contrast(ERROR, ERROR_FILL) >= 4.5);
        assert!(contrast(WARNING, WARNING_FILL) >= 4.5);
        assert!(contrast(CONTROL_BORDER, IVORY) >= 3.0);
        assert!(contrast(CONTROL_BORDER, SURFACE) >= 3.0);
    }

    #[test]
    fn installed_theme_reaches_controls_in_a_dark_host() {
        let ctx = egui::Context::default();
        install(&ctx);
        let output = ctx.run(
            egui::RawInput {
                system_theme: Some(egui::Theme::Dark),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    assert_eq!(ui.visuals().panel_fill, IVORY);
                    assert_eq!(ui.visuals().text_color(), CHARCOAL);
                    assert_eq!(ui.visuals().selection.bg_fill, SAGE);
                    assert_eq!(ui.visuals().widgets.active.bg_stroke.color, FOREST);
                    assert_eq!(ui.visuals().error_fg_color, ERROR);
                    assert_eq!(ui.visuals().warn_fg_color, WARNING);
                    ui.label("The Clerk");
                    let _ = ui.button("Open PDF");
                });
            },
        );
        assert_eq!(ctx.theme(), egui::Theme::Light);
        assert!(!output.shapes.is_empty());
    }
}

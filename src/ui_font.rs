//! Typeface for the application chrome. It is never applied to PDF content.

use eframe::egui::{Context, FontData, FontDefinitions, FontFamily};

const INTER: &[u8] = include_bytes!("../assets/fonts/Inter-Regular.ttf");
const INTER_NAME: &str = "inter-ui";

fn inter_fonts() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    fonts
        .font_data
        .insert(INTER_NAME.into(), FontData::from_static(INTER).into());
    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .insert(0, INTER_NAME.into());
    fonts
}

pub fn configure_inter(ctx: &Context) {
    ctx.set_fonts(inter_fonts());
}

#[cfg(test)]
mod tests {
    #[test]
    fn bundled_inter_is_a_usable_ui_font() {
        let font = ttf_parser::Face::parse(super::INTER, 0).unwrap();
        assert!(font.glyph_index('A').is_some());
        assert!(font.glyph_index('é').is_some());
        let fonts = super::inter_fonts();
        assert_eq!(
            fonts.families[&eframe::egui::FontFamily::Proportional][0],
            super::INTER_NAME
        );
        assert!(fonts.families[&eframe::egui::FontFamily::Proportional].len() > 1);
        let ctx = eframe::egui::Context::default();
        super::configure_inter(&ctx);
        let _ = ctx.run(Default::default(), |ctx| {
            eframe::egui::CentralPanel::default().show(ctx, |ui| {
                ui.label("The Clerk");
            });
        });
    }
}

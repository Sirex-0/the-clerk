//! Typeface for the application chrome. It is never applied to PDF content.

use eframe::egui::{Context, FontData, FontDefinitions, FontFamily, FontId};

const INTER: &[u8] = include_bytes!("../assets/fonts/Inter-Regular.ttf");
const INTER_NAME: &str = "inter-ui";
const EDITORIAL: &[u8] = include_bytes!("../assets/fonts/PlayfairDisplay-Bold.ttf");
const EDITORIAL_NAME: &str = "clerk-editorial";

fn desktop_fonts() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    fonts
        .font_data
        .insert(INTER_NAME.into(), FontData::from_static(INTER).into());
    let proportional = fonts.families.entry(FontFamily::Proportional).or_default();
    proportional.insert(0, INTER_NAME.into());
    let mut editorial = Vec::with_capacity(1 + proportional.len());
    editorial.push(EDITORIAL_NAME.into());
    editorial.extend(proportional.iter().cloned());
    fonts.font_data.insert(
        EDITORIAL_NAME.into(),
        FontData::from_static(EDITORIAL).into(),
    );
    fonts.families.insert(editorial_family(), editorial);
    fonts
}

fn editorial_family() -> FontFamily {
    FontFamily::Name(EDITORIAL_NAME.into())
}

/// A display face for selected app headings; body controls stay Inter.
pub fn editorial(size: f32) -> FontId {
    FontId::new(size, editorial_family())
}

pub fn configure_inter(ctx: &Context) {
    ctx.set_fonts(desktop_fonts());
}

#[cfg(test)]
mod tests {
    #[test]
    fn bundled_inter_is_a_usable_ui_font() {
        let font = ttf_parser::Face::parse(super::INTER, 0).unwrap();
        assert!(font.glyph_index('A').is_some());
        assert!(font.glyph_index('é').is_some());
        let fonts = super::desktop_fonts();
        assert_eq!(
            fonts.families[&eframe::egui::FontFamily::Proportional][0],
            super::INTER_NAME
        );
        assert!(fonts.families[&eframe::egui::FontFamily::Proportional].len() > 1);
        let editorial = ttf_parser::Face::parse(super::EDITORIAL, 0).unwrap();
        assert!(editorial.glyph_index('G').is_some());
        assert!(editorial.glyph_index('é').is_some());
        assert_eq!(
            fonts.families[&super::editorial_family()][0],
            super::EDITORIAL_NAME
        );
        assert_eq!(
            fonts.families[&super::editorial_family()][1],
            super::INTER_NAME
        );
        let ctx = eframe::egui::Context::default();
        super::configure_inter(&ctx);
        let _ = ctx.run(Default::default(), |ctx| {
            eframe::egui::CentralPanel::default().show(ctx, |ui| {
                ui.label("The Clerk");
                ui.label(
                    eframe::egui::RichText::new("Good afternoon").font(super::editorial(30.0)),
                );
            });
        });
    }
}

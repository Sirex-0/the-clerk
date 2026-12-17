//! Document magnification in PDF page space, independent of the preview raster
//! resolution and the app's own DPI scaling.

use std::path::Path;

use eframe::egui::{vec2, Button, ComboBox, Pos2, Rect, Ui, Vec2};
use lopdf::{Document, Object, ObjectId};

const MIN: f32 = 10.0;
const MAX: f32 = 400.0;
const MAX_DISPLAY_EDGE: f32 = 20_000.0;
const STEPS: &[f32] = &[
    10.0, 25.0, 50.0, 75.0, 100.0, 125.0, 150.0, 200.0, 300.0, 400.0,
];
const GUTTER: Vec2 = vec2(35.0, 25.0);

#[derive(Clone, Copy, Default, PartialEq)]
enum Mode {
    #[default]
    FitPage,
    FitWidth,
    Fixed(f32),
}

#[derive(Clone, Copy)]
struct Visible {
    viewport: Rect,
    page: Rect,
}

#[derive(Clone, Copy)]
struct Anchor {
    fraction: Vec2,
    from_viewport: Vec2,
}

#[derive(Default)]
pub(super) struct Zoom {
    mode: Mode,
    shown: f32,
    visible: Option<Visible>,
    anchor: Option<Anchor>,
    reset_offset: bool,
}

pub(super) struct Layout {
    pub content: Vec2,
    pub page_size: Vec2,
    pub offset: Option<Vec2>,
}

impl Zoom {
    pub(super) fn reset_scroll(&mut self) {
        self.visible = None;
        self.anchor = None;
        self.reset_offset = true;
    }

    fn change(&mut self, mode: Mode, point: Option<Pos2>) {
        if self.mode == mode {
            return;
        }
        self.anchor = self.visible.map(|view| {
            let point = point.unwrap_or_else(|| view.viewport.center());
            Anchor {
                fraction: ((point - view.page.min) / view.page.size())
                    .clamp(Vec2::ZERO, Vec2::splat(1.0)),
                from_viewport: (point - view.viewport.min).clamp(Vec2::ZERO, view.viewport.size()),
            }
        });
        self.mode = mode;
    }

    pub(super) fn layout(
        &mut self,
        ui: &Ui,
        available: Vec2,
        raster: Vec2,
        width_dips: Option<f32>,
    ) -> Layout {
        let outer = Rect::from_min_size(ui.cursor().min, available);
        if ui.rect_contains_pointer(outer) {
            let (point, delta) = ui.input(|input| (input.pointer.hover_pos(), input.zoom_delta()));
            if delta.is_finite() && (delta - 1.0).abs() > f32::EPSILON {
                let old = if self.shown > 0.0 {
                    self.shown
                } else {
                    Self::measure(self.mode, available, raster, width_dips).1
                };
                self.change(Mode::Fixed((old * delta).clamp(MIN, MAX)), point);
            }
        }
        let (page_size, shown) = Self::measure(self.mode, available, raster, width_dips);
        self.shown = shown;
        let content = (page_size + GUTTER).max(available);
        let offset = if std::mem::take(&mut self.reset_offset) {
            self.anchor = None;
            Some(Vec2::ZERO)
        } else {
            self.anchor.take().map(|anchor| {
                let origin = (content - page_size) * 0.5;
                let position = origin + page_size * anchor.fraction - anchor.from_viewport;
                position.clamp(Vec2::ZERO, content - available)
            })
        };
        Layout {
            content,
            page_size,
            offset,
        }
    }

    fn measure(mode: Mode, available: Vec2, raster: Vec2, width_dips: Option<f32>) -> (Vec2, f32) {
        let base = width_dips.unwrap_or(raster.x) / raster.x;
        let fit = (available - GUTTER).max(Vec2::splat(1.0)) / raster;
        let scale = match mode {
            Mode::FitPage => fit.x.min(fit.y),
            Mode::FitWidth => fit.x,
            Mode::Fixed(percent) => base * percent / 100.0,
        }
        .min(MAX_DISPLAY_EDGE / raster.x.max(raster.y));
        (raster * scale, scale / base * 100.0)
    }

    pub(super) fn viewport(&mut self, viewport: Rect, page: Rect) {
        if viewport.is_positive() && page.is_positive() {
            self.visible = Some(Visible { viewport, page });
        }
    }

    pub(super) fn controls(&mut self, ui: &mut Ui, physical: bool) {
        let shown = if self.shown > 0.0 { self.shown } else { 100.0 };
        if ui
            .add_enabled(shown > MIN, Button::new("-").min_size(vec2(24.0, 23.0)))
            .on_hover_text("Zoom out")
            .clicked()
        {
            let lower = STEPS
                .iter()
                .copied()
                .rev()
                .find(|p| *p < shown - 0.1)
                .unwrap_or(MIN);
            self.change(Mode::Fixed(lower), None);
        }
        let size_hint = if physical {
            "Page zoom. Ctrl + scroll over the page to zoom under the pointer."
        } else {
            "Relative zoom. The original page dimensions could not be measured."
        };
        ComboBox::from_id_salt("pdf-page-zoom-percent")
            .selected_text(format!("{shown:.0}%"))
            .width(63.0)
            .show_ui(ui, |ui| {
                for &percent in STEPS {
                    let active = matches!(self.mode, Mode::Fixed(current) if (current - percent).abs() < 0.1);
                    if ui.selectable_label(active, format!("{percent:.0}%")).clicked() {
                        self.change(Mode::Fixed(percent), None);
                    }
                }
            })
            .response
            .on_hover_text(size_hint);
        if ui
            .add_enabled(shown < MAX, Button::new("+").min_size(vec2(24.0, 23.0)))
            .on_hover_text("Zoom in")
            .clicked()
        {
            let higher = STEPS
                .iter()
                .copied()
                .find(|p| *p > shown + 0.1)
                .unwrap_or(MAX);
            self.change(Mode::Fixed(higher), None);
        }
        let fit_page = self.mode == Mode::FitPage;
        let fit_width = self.mode == Mode::FitWidth;
        ui.menu_button("Fit", |ui| {
            if ui.selectable_label(fit_page, "Fit page").clicked() {
                self.change(Mode::FitPage, None);
                ui.close_menu();
            }
            if ui.selectable_label(fit_width, "Fit width").clicked() {
                self.change(Mode::FitWidth, None);
                ui.close_menu();
            }
        })
        .response
        .on_hover_text("Fit the page or its width to the document view");
    }
}

fn inherited<'a>(doc: &'a Document, mut page: ObjectId, key: &[u8]) -> Option<&'a Object> {
    for _ in 0..64 {
        let dictionary = doc.get_dictionary(page).ok()?;
        if let Ok(value) = dictionary.get(key) {
            let value = doc.dereference(value).ok()?.1;
            if !matches!(value, Object::Null) {
                return Some(value);
            }
        }
        page = dictionary.get(b"Parent").ok()?.as_reference().ok()?;
    }
    None
}

fn number(doc: &Document, value: &Object) -> Option<f64> {
    let n = match doc.dereference(value).ok()?.1 {
        Object::Integer(n) => *n as f64,
        Object::Real(n) => f64::from(*n),
        _ => return None,
    };
    (n.is_finite() && n.abs() <= 1.0e12).then_some(n)
}

fn bounds(doc: &Document, value: &Object) -> Option<[f64; 4]> {
    let array = value.as_array().ok()?;
    let [a, b, c, d] = array.as_slice() else {
        return None;
    };
    let (x0, y0, x1, y1) = (
        number(doc, a)?,
        number(doc, b)?,
        number(doc, c)?,
        number(doc, d)?,
    );
    Some([x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)])
}

/// Return the width of the visible, rotated page in device-independent pixels.
/// 100% maps one 1/72-inch PDF point to 4/3 logical pixels (96 DIPs per inch).
/// If a preview renders despite broken/missing page metrics, use relative zoom.
pub(super) fn page_width_dips(input: &Path, page: u32) -> Option<f32> {
    let length = input.metadata().ok()?.len();
    if !(1..=128 * 1024 * 1024).contains(&length) {
        return None;
    }
    let doc = Document::load(input).ok()?;
    let id = *doc.get_pages().get(&page)?;
    let [mut x0, mut y0, mut x1, mut y1] = bounds(&doc, inherited(&doc, id, b"MediaBox")?)?;
    if let Some(crop) = inherited(&doc, id, b"CropBox") {
        let [cx0, cy0, cx1, cy1] = bounds(&doc, crop)?;
        (x0, y0, x1, y1) = (x0.max(cx0), y0.max(cy0), x1.min(cx1), y1.min(cy1));
    }
    let rotate = if let Some(rotation) = inherited(&doc, id, b"Rotate") {
        rotation.as_i64().ok()?
    } else {
        0
    };
    if rotate % 90 != 0 || x1 <= x0 || y1 <= y0 {
        return None;
    }
    let unit = match doc.get_dictionary(id).ok()?.get(b"UserUnit") {
        Ok(Object::Null) | Err(_) => 1.0,
        Ok(value) => number(&doc, value)?,
    };
    let w = if rotate.rem_euclid(180) == 0 {
        x1 - x0
    } else {
        y1 - y0
    };
    let dips = (w * unit * (4.0 / 3.0)) as f32;
    ((0.0..=1.0e8).contains(&dips) && dips > 0.0).then_some(dips)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_percent_is_independent_of_raster_resolution() {
        let viewport = vec2(410.0, 550.0);
        let (a, p) = Zoom::measure(
            Mode::Fixed(100.0),
            viewport,
            vec2(306.0, 396.0),
            Some(816.0),
        );
        let (b, _) = Zoom::measure(
            Mode::Fixed(100.0),
            viewport,
            vec2(612.0, 792.0),
            Some(816.0),
        );
        assert!((p - 100.0).abs() < 0.001);
        assert_eq!(a, b);
        assert!((a.x - 816.0).abs() < 0.001 && (a.y - 1056.0).abs() < 0.001);
        let (fit, _) = Zoom::measure(Mode::FitPage, viewport, vec2(612.0, 792.0), Some(816.0));
        assert!(fit.x < viewport.x && fit.y < viewport.y);
        let (fit_width, _) = Zoom::measure(
            Mode::FitWidth,
            vec2(500.0, 200.0),
            vec2(612.0, 792.0),
            Some(816.0),
        );
        assert!((fit_width.x - 465.0).abs() < 0.001);
        assert!(fit_width.y > 200.0);
    }

    #[test]
    fn anchor_captures_the_fraction_of_the_rendered_page() {
        let mut zoom = Zoom::default();
        let screen = Rect::from_min_size(eframe::egui::pos2(30.0, 40.0), vec2(400.0, 450.0));
        let page = Rect::from_min_size(eframe::egui::pos2(65.0, 60.0), vec2(300.0, 395.0));
        let live = page.min + page.size() * vec2(0.3, 0.6);
        zoom.viewport(screen, page);
        zoom.change(Mode::Fixed(200.0), Some(live));
        let anchor = zoom.anchor.unwrap();
        assert!((anchor.fraction - vec2(0.3, 0.6)).length() < 0.0001);
        assert_eq!(anchor.from_viewport, live - screen.min);
    }
}

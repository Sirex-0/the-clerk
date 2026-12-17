use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    time::SystemTime,
};

use anyhow::{ensure, Context};
use eframe::egui::{self, vec2, Align2, Color32, FontId, Rect, RichText, Sense, Stroke, Ui};
use the_clerk::thumbnails::{self, Thumbnail};

use super::{ACCENT, INK, LINE, MUTED, SELECTED, SHEET};

const PER_SCREEN: usize = 9;
const PREVIEW_EDGE: u32 = 136;
const MAX_CACHED: usize = 36;
const MAX_ORGANIZER_PAGES: u32 = 8_192;

enum Ready {
    Count(u32),
    Images(Vec<Thumbnail>),
}

type PreviewResult = anyhow::Result<Ready>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SourceStamp {
    bytes: u64,
    modified: SystemTime,
}

impl SourceStamp {
    fn read(path: &Path) -> anyhow::Result<Self> {
        let info = std::fs::metadata(path).context("Could not check the PDF source")?;
        ensure!(info.is_file(), "Choose a PDF file");
        Ok(Self {
            bytes: info.len(),
            modified: info
                .modified()
                .context("Cannot read the PDF's last-modified time")?,
        })
    }

    pub fn verify(self, path: &Path) -> anyhow::Result<()> {
        ensure!(
            Self::read(path)? == self,
            "The source PDF changed after previews loaded. Reload it and check the page order before saving."
        );
        Ok(())
    }
}

#[derive(Default)]
pub struct Organizer {
    path: PathBuf,
    stamp: Option<SourceStamp>,
    count: Option<u32>,
    order: Vec<u32>,
    previews: HashMap<u32, egui::TextureHandle>,
    loading: Option<Receiver<PreviewResult>>,
    error: Option<String>,
    selected: Option<u32>,
    dragged: Option<u32>,
    screen: usize,
    move_position: usize,
    manual: bool,
}

impl Organizer {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn manual(&self) -> bool {
        self.manual
    }

    pub fn source_stamp(&self, path: &Path) -> Option<SourceStamp> {
        (self.path == path).then_some(self.stamp).flatten()
    }

    fn open(&mut self, path: &Path, ctx: &egui::Context) {
        self.reset();
        self.path = path.to_path_buf();
        match SourceStamp::read(path) {
            Ok(stamp) => {
                self.stamp = Some(stamp);
                self.load(ctx, None);
            }
            Err(error) => self.error = Some(format!("{error:#}")),
        }
    }

    fn load(&mut self, ctx: &egui::Context, pages: Option<Vec<u32>>) {
        let path = self.path.clone();
        let stamp = self.stamp;
        let ctx = ctx.clone();
        let (sender, receiver) = mpsc::channel();
        match std::thread::Builder::new()
            .name("clerk-preview".into())
            .spawn(move || {
                let result = (|| {
                    if let Some(stamp) = stamp {
                        stamp.verify(&path)?;
                    }
                    let result = if let Some(pages) = pages {
                        thumbnails::render_pages(&path, PREVIEW_EDGE, &pages).map(Ready::Images)
                    } else {
                        thumbnails::page_count(&path).map(Ready::Count)
                    }?;
                    if let Some(stamp) = stamp {
                        stamp.verify(&path)?;
                    }
                    Ok(result)
                })();
                let _ = sender.send(result);
                ctx.request_repaint();
            }) {
            Ok(_) => self.loading = Some(receiver),
            Err(error) => self.error = Some(format!("Could not start the page preview: {error}")),
        }
    }

    fn poll(&mut self, ctx: &egui::Context, pages: &mut String) {
        let Some(receiver) = &self.loading else {
            return;
        };
        match receiver.try_recv() {
            Ok(Ok(Ready::Count(count))) => {
                if !(1..=MAX_ORGANIZER_PAGES).contains(&count) {
                    self.error = Some(format!("Previews support PDFs of up to {MAX_ORGANIZER_PAGES} pages. Enter page numbers instead."));
                } else {
                    self.count = Some(count);
                    self.order = parse_order(pages, count).unwrap_or_else(|| (1..=count).collect());
                    if pages.trim().is_empty() && !self.manual {
                        self.write_order(pages);
                    }
                }
            }
            Ok(Ok(Ready::Images(images))) => {
                if self.previews.len() + images.len() > MAX_CACHED {
                    self.previews.clear();
                }
                for thumbnail in images {
                    let image = egui::ColorImage::from_rgba_unmultiplied(
                        [thumbnail.width as usize, thumbnail.height as usize],
                        &thumbnail.rgba,
                    );
                    let preview = ctx.load_texture(
                        format!("clerk/page/{}", thumbnail.page),
                        image,
                        egui::TextureOptions::LINEAR,
                    );
                    self.previews.insert(thumbnail.page, preview);
                }
            }
            Ok(Err(error)) => self.error = Some(format!("Could not load page previews: {error:#}")),
            Err(TryRecvError::Disconnected) => {
                self.error = Some("The page preview stopped unexpectedly.".into())
            }
            Err(TryRecvError::Empty) => return,
        }
        self.loading = None;
    }

    fn write_order(&self, pages: &mut String) {
        *pages = self
            .order
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
    }

    fn move_to(&mut self, page: u32, target: usize) -> bool {
        let Some(current) = self.order.iter().position(|&item| item == page) else {
            return false;
        };
        if current == target || target >= self.order.len() {
            return false;
        }
        self.order.remove(current);
        self.order.insert(target, page);
        self.selected = Some(page);
        self.move_position = target + 1;
        self.screen = target / PER_SCREEN;
        true
    }

    pub fn show(&mut self, ui: &mut Ui, path: &Path, pages: &mut String) -> bool {
        let before = pages.clone();
        if self.path != path {
            self.open(path, ui.ctx());
        }
        self.poll(ui.ctx(), pages);
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Page order").strong());
            let label = if self.manual { "Use thumbnails" } else { "Enter page numbers instead" };
            if ui.button(label).clicked() {
                if self.manual {
                    if let Some(count) = self.count {
                        if let Some(order) = parse_order(pages, count) {
                            self.order = order;
                            self.screen = 0;
                            self.selected = None;
                            self.write_order(pages);
                            self.manual = false;
                            self.error = None;
                        } else {
                            self.error = Some("Use distinct page numbers within the source PDF before switching back.".into());
                        }
                    } else {
                        self.manual = false;
                    }
                } else {
                    self.manual = true;
                }
            }
        });
        if let Some(error) = &self.error {
            ui.label(RichText::new(error).small().color(MUTED));
            if ui.button("Reload PDF and reset order").clicked() {
                pages.clear();
                self.open(path, ui.ctx());
            }
        }
        if self.manual {
            return before != *pages;
        }
        if self.count.is_none() {
            if self.loading.is_some() {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Reading the page list…");
                });
            } else {
                ui.label("Use the page-number field if thumbnails cannot be loaded.");
            }
            return before != *pages;
        }

        ui.label(
            RichText::new("Drag a page onto another position, or select it to move or remove it.")
                .small()
                .color(MUTED),
        );
        let screens = self.order.len().max(1).div_ceil(PER_SCREEN);
        self.screen = self.screen.min(screens - 1);
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(self.screen > 0, egui::Button::new("Previous"))
                .clicked()
            {
                self.screen -= 1;
            }
            ui.label(format!("{} of {} thumbnail sets", self.screen + 1, screens));
            if ui
                .add_enabled(self.screen + 1 < screens, egui::Button::new("Next"))
                .clicked()
            {
                self.screen += 1;
            }
            if ui.button("Reset order").clicked() {
                self.order = (1..=self.count.unwrap_or(0)).collect();
                self.screen = 0;
                self.selected = None;
                self.dragged = None;
                self.write_order(pages);
            }
            if self.error.is_none()
                && ui
                    .button("Reload PDF")
                    .on_hover_text("Reload the source and reset the page order")
                    .clicked()
            {
                pages.clear();
                self.open(path, ui.ctx());
            }
        });
        let row_start = self.screen * PER_SCREEN;
        let visible = self
            .order
            .iter()
            .skip(row_start)
            .take(PER_SCREEN)
            .copied()
            .collect::<Vec<_>>();
        if self.loading.is_none() && self.error.is_none() {
            let missing = visible
                .iter()
                .copied()
                .filter(|p| !self.previews.contains_key(p))
                .collect::<Vec<_>>();
            if !missing.is_empty() {
                self.load(ui.ctx(), Some(missing));
            }
        }
        if ui
            .ctx()
            .input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.dragged = None;
        }
        let pointer_up = ui.input(|i| i.pointer.any_released());
        let pointer = ui.input(|i| i.pointer.interact_pos());
        let mut target = None;
        let width = ((ui.available_width() - 16.0) / 3.0).clamp(60.0, 146.0);
        egui::ScrollArea::vertical()
            .id_salt("page-thumbnail-grid")
            .max_height(240.0)
            .show(ui, |ui| {
                for (row, group) in visible.chunks(3).enumerate() {
                    ui.horizontal(|ui| {
                        for (column, &page) in group.iter().enumerate() {
                            let position = row_start + row * 3 + column;
                            let (rect, response) =
                                ui.allocate_exact_size(vec2(width, 104.0), Sense::click_and_drag());
                            let label = format!("Page {page}");
                            response.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::WidgetType::Button,
                                    ui.is_enabled(),
                                    &label,
                                )
                            });
                            if response.clicked() || response.drag_started() {
                                self.selected = Some(page);
                                self.move_position = position + 1;
                            }
                            if response.drag_started() {
                                self.dragged = Some(page);
                            }
                            let hovered_target = ui.is_rect_visible(rect)
                                && pointer.is_some_and(|p| rect.contains(p));
                            if hovered_target && pointer_up && self.dragged.is_some() {
                                target = Some(position);
                            }
                            let highlighted = self.selected == Some(page)
                                || (hovered_target && self.dragged.is_some());
                            if ui.is_rect_visible(rect) {
                                let painter = ui.painter();
                                painter.rect(
                                    rect,
                                    6,
                                    if highlighted { SELECTED } else { SHEET },
                                    Stroke::new(1.0_f32, if highlighted { ACCENT } else { LINE }),
                                    egui::StrokeKind::Inside,
                                );
                                let space = Rect::from_min_size(
                                    rect.min + vec2(6.0, 6.0),
                                    vec2(width - 12.0, 73.0),
                                );
                                if let Some(image) = self.previews.get(&page) {
                                    let size = image.size_vec2();
                                    let ratio =
                                        (space.width() / size.x).min(space.height() / size.y);
                                    let image_rect =
                                        Rect::from_center_size(space.center(), size * ratio);
                                    painter.image(
                                        image.id(),
                                        image_rect,
                                        Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                                        Color32::WHITE,
                                    );
                                } else {
                                    painter.text(
                                        space.center(),
                                        Align2::CENTER_CENTER,
                                        page.to_string(),
                                        FontId::proportional(24.0),
                                        MUTED,
                                    );
                                }
                                painter.text(
                                    rect.center_bottom() - vec2(0.0, 11.0),
                                    Align2::CENTER_CENTER,
                                    label,
                                    FontId::proportional(13.0),
                                    INK,
                                );
                            }
                        }
                    });
                }
            });
        if pointer_up {
            if let (Some(from), Some(to)) = (self.dragged.take(), target) {
                if self.move_to(from, to) {
                    self.write_order(pages);
                }
            }
        }

        if let Some(page) = self.selected {
            if let Some(pos) = self.order.iter().position(|&number| number == page) {
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!("Page {page}: position {}", pos + 1));
                    let key = |key| {
                        ui.ctx()
                            .input_mut(|i| i.consume_key(egui::Modifiers::ALT, key))
                    };
                    let earlier_key = key(egui::Key::ArrowLeft);
                    let later_key = key(egui::Key::ArrowRight);
                    let earlier = ui
                        .add_enabled(pos > 0, egui::Button::new("Earlier"))
                        .on_hover_text("Alt + Left")
                        .clicked()
                        || earlier_key;
                    let later = ui
                        .add_enabled(pos + 1 < self.order.len(), egui::Button::new("Later"))
                        .on_hover_text("Alt + Right")
                        .clicked()
                        || later_key;
                    if (earlier && pos > 0 && self.move_to(page, pos - 1))
                        || (later && self.move_to(page, pos + 1))
                    {
                        self.write_order(pages);
                    }
                    if ui
                        .add_enabled(self.order.len() > 1, egui::Button::new("Remove from copy"))
                        .clicked()
                    {
                        self.order.retain(|&number| number != page);
                        self.selected = None;
                        self.write_order(pages);
                    }
                });
                if self.selected.is_some() {
                    ui.horizontal(|ui| {
                        ui.label("Move to position");
                        ui.add(
                            egui::DragValue::new(&mut self.move_position)
                                .range(1..=self.order.len()),
                        );
                        if ui.button("Move").clicked()
                            && self.move_to(page, self.move_position.saturating_sub(1))
                        {
                            self.write_order(pages);
                        }
                    });
                }
            }
        }
        let changed = before != *pages;
        if changed {
            ui.ctx().request_repaint();
        }
        changed
    }
}

fn parse_order(pages: &str, count: u32) -> Option<Vec<u32>> {
    if pages.trim().is_empty() {
        return Some((1..=count).collect());
    }
    let mut seen = HashSet::new();
    pages
        .split(',')
        .map(|s| {
            let page = s.trim().parse().ok()?;
            (page > 0 && page <= count && seen.insert(page)).then_some(page)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_preserves_source_page_ids_and_page_map() {
        let mut state = Organizer {
            order: vec![1, 2, 3, 4],
            ..Default::default()
        };
        assert!(state.move_to(1, 2));
        assert_eq!(state.order, [2, 3, 1, 4]);
        let mut pages = String::new();
        state.write_order(&mut pages);
        assert_eq!(pages, "2,3,1,4");
        assert_eq!(parse_order(&pages, 4), Some(vec![2, 3, 1, 4]));
        assert!(parse_order("2,2", 4).is_none());
    }

    #[test]
    fn stale_source_stamp_prevents_applying_outdated_previews() -> anyhow::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(file.path(), b"first version")?;
        let stamp = SourceStamp::read(file.path())?;
        assert!(stamp.verify(file.path()).is_ok());
        std::fs::write(file.path(), b"updated PDF content")?;
        assert!(stamp.verify(file.path()).is_err());
        Ok(())
    }

    #[test]
    fn pointer_drag_and_keyboard_reorder_visible_pages() {
        let ctx = egui::Context::default();
        let mut state = Organizer {
            path: PathBuf::from("test.pdf"),
            count: Some(4),
            order: vec![1, 2, 3, 4],
            error: Some("Previews are synthetic".into()),
            ..Default::default()
        };
        let mut order = String::from("1,2,3,4");
        let mut frame = |events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(650.0, 500.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        state.show(ui, Path::new("test.pdf"), &mut order);
                    });
                },
            )
        };
        let first = frame(vec![]);
        let point = |page: &str| {
            first
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Text(text) if text.galley.text() == page => {
                        Some(text.visual_bounding_rect().center())
                    }
                    _ => None,
                })
                .unwrap()
        };
        let from = point("Page 1");
        let to = point("Page 3");
        let pointer = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = frame(vec![egui::Event::PointerMoved(from), pointer(from, true)]);
        let _ = frame(vec![egui::Event::PointerMoved(to)]);
        let _ = frame(vec![pointer(to, false)]);
        let _ = frame(vec![egui::Event::Key {
            key: egui::Key::ArrowLeft,
            physical_key: None,
            modifiers: egui::Modifiers::ALT,
            pressed: true,
            repeat: false,
        }]);
        assert_eq!(state.order, [2, 1, 3, 4]);
        assert_eq!(order, "2,1,3,4");
    }
}

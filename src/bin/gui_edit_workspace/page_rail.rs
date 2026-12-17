//! Read-only, virtualized page thumbnails for the document view. These
//! navigate pages; the separate Organize tool owns changes to page order.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::mpsc::{self, Receiver, TryRecvError},
};

use eframe::egui::{
    self, vec2, Align2, Color32, FontId, Rect, RichText, Sense, Stroke, StrokeKind, Ui,
};

use super::{render_at, ACCENT, INK, LINE, MUTED, PAPER, SELECTED};

pub(super) const WIDTH: f32 = 128.0;
const ROW: f32 = 131.0;
const EDGE: u32 = 144;
const MAX_CACHED: usize = 20;
const MAX_BATCH: usize = 3;
const MAX_PAGES: u32 = 8_192;

type ThumbnailResult = (u32, anyhow::Result<image::RgbaImage>);

pub(super) struct Document<'a> {
    pub path: &'a Path,
    pub ticket: u64,
    pub current: u32,
    pub count: u32,
    pub height: f32,
}

struct Pending {
    ticket: u64,
    result: Receiver<ThumbnailResult>,
}

#[derive(Default)]
pub(super) struct Rail {
    ticket: u64,
    last_selected: u32,
    images: HashMap<u32, egui::TextureHandle>,
    failed: HashSet<u32>,
    pending: Option<Pending>,
}

impl Rail {
    fn poll(&mut self, ctx: &egui::Context, ticket: u64) {
        if ticket != self.ticket {
            self.ticket = ticket;
            self.last_selected = 0;
            self.images.clear();
            self.failed.clear();
        }
        let Some(pending) = self.pending.as_ref() else {
            return;
        };
        loop {
            match pending.result.try_recv() {
                Ok((page, result)) if pending.ticket == ticket => match result {
                    Ok(pixels) => {
                        if self.images.len() >= MAX_CACHED {
                            self.images.clear();
                        }
                        let size = [pixels.width() as usize, pixels.height() as usize];
                        let image = egui::ColorImage::from_rgba_unmultiplied(size, pixels.as_raw());
                        self.images.insert(
                            page,
                            ctx.load_texture(
                                "clerk-page-rail",
                                image,
                                egui::TextureOptions::LINEAR,
                            ),
                        );
                    }
                    Err(_) => {
                        self.failed.insert(page);
                    }
                },
                Ok(_) => {} // A result from a different document or refresh.
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.pending = None;
                    break;
                }
            }
        }
    }

    fn load(&mut self, ctx: &egui::Context, document: &Document<'_>, pages: Vec<u32>) {
        if pages.is_empty() || self.pending.is_some() {
            return;
        }
        let (sender, result) = mpsc::channel();
        let path = document.path.to_path_buf();
        let ctx = ctx.clone();
        let ticket = document.ticket;
        if std::thread::Builder::new()
            .name("clerk-page-rail".into())
            .spawn(move || {
                for page in pages {
                    let thumbnail = render_at(&path, page, EDGE, EDGE).and_then(|frame| {
                        anyhow::ensure!(frame.page == page, "PDF page count changed");
                        Ok(frame.pixels)
                    });
                    if sender.send((page, thumbnail)).is_err() {
                        break;
                    }
                    ctx.request_repaint();
                }
                drop(sender);
                ctx.request_repaint();
            })
            .is_ok()
        {
            self.pending = Some(Pending { ticket, result });
        }
    }

    pub(super) fn show(&mut self, ui: &mut Ui, document: Document<'_>) -> Option<u32> {
        self.poll(ui.ctx(), document.ticket);
        ui.set_width(WIDTH);
        ui.set_max_width(WIDTH);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Pages").strong().color(INK));
            if document.count > 0 {
                ui.label(
                    RichText::new(format!("({})", document.count))
                        .small()
                        .color(MUTED),
                );
            }
        });
        ui.separator();
        if document.count == 0 {
            ui.label(
                RichText::new("Thumbnails appear when the PDF opens.")
                    .small()
                    .color(MUTED),
            );
            return None;
        }
        let mut area = egui::ScrollArea::vertical()
            .id_salt(("document-page-rail", document.ticket))
            .max_height((document.height - 28.0).max(110.0))
            .auto_shrink([false, false]);
        if self.last_selected != document.current {
            // Follow next/previous or direct page navigation; normal
            // scrolling the thumbnail strip does not change the selection.
            let row = document.current.saturating_sub(2).min(MAX_PAGES - 1);
            area = area.vertical_scroll_offset(row as f32 * (ROW + ui.spacing().item_spacing.y));
            self.last_selected = document.current;
        }
        let mut missing = Vec::new();
        let mut chosen = None;
        area.show_rows(
            ui,
            ROW,
            document.count.min(MAX_PAGES) as usize,
            |ui, rows| {
                for index in rows {
                    let page = index as u32 + 1;
                    if !self.failed.contains(&page)
                        && !self.images.contains_key(&page)
                        && missing.len() < MAX_BATCH
                    {
                        missing.push(page);
                    }
                    let (rect, response) = ui.allocate_exact_size(
                        vec2(ui.available_width().min(WIDTH - 3.0), ROW),
                        Sense::click(),
                    );
                    let label = format!("Page {page}");
                    response.widget_info(|| {
                        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), &label)
                    });
                    if response.clicked() {
                        chosen = Some(page);
                    }
                    let selected = page == document.current;
                    let painter = ui.painter();
                    painter.rect(
                        rect,
                        7,
                        if selected {
                            SELECTED
                        } else if response.hovered() {
                            super::super::gui_theme::HOVER
                        } else {
                            PAPER
                        },
                        Stroke::new(
                            1.0_f32,
                            if selected {
                                ACCENT
                            } else {
                                Color32::TRANSPARENT
                            },
                        ),
                        StrokeKind::Inside,
                    );
                    let space = Rect::from_center_size(
                        rect.center_top() + vec2(0.0, 54.0),
                        vec2(86.0, 96.0),
                    );
                    if let Some(image) = self.images.get(&page) {
                        let size = image.size_vec2();
                        let scale = (space.width() / size.x).min(space.height() / size.y);
                        let frame = Rect::from_center_size(space.center(), size * scale);
                        painter.image(
                            image.id(),
                            frame,
                            Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                            Color32::WHITE,
                        );
                        painter.rect_stroke(
                            frame,
                            1.0,
                            Stroke::new(
                                if selected { 1.5_f32 } else { 1.0_f32 },
                                if selected { ACCENT } else { LINE },
                            ),
                            StrokeKind::Outside,
                        );
                    } else {
                        let blank = Rect::from_center_size(space.center(), vec2(63.0, 87.0));
                        painter.rect(
                            blank,
                            3,
                            Color32::WHITE,
                            Stroke::new(1.0_f32, if selected { ACCENT } else { LINE }),
                            StrokeKind::Inside,
                        );
                    }
                    let number_center = rect.center_bottom() - vec2(0.0, 14.0);
                    if selected {
                        painter.rect_filled(
                            Rect::from_center_size(number_center, vec2(27.0, 20.0)),
                            5,
                            ACCENT,
                        );
                    }
                    painter.text(
                        number_center,
                        Align2::CENTER_CENTER,
                        page.to_string(),
                        FontId::proportional(12.0),
                        if selected { Color32::WHITE } else { MUTED },
                    );
                }
            },
        );
        self.load(ui.ctx(), &document, missing);
        chosen
    }
}

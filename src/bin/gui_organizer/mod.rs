use std::{
    collections::{HashMap, HashSet, VecDeque},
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
const MAX_HISTORY: usize = 32;

struct OrderSnapshot {
    order: Vec<u32>,
    selected: Option<u32>,
    screen: usize,
}

#[derive(Clone, Copy)]
enum HistoryAction {
    Undo,
    Redo,
}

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
    undo: VecDeque<OrderSnapshot>,
    redo: VecDeque<OrderSnapshot>,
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

    fn remember_order(&mut self) {
        self.redo.clear();
        if self.undo.len() == MAX_HISTORY {
            self.undo.pop_front();
        }
        self.undo.push_back(OrderSnapshot {
            order: self.order.clone(),
            selected: self.selected,
            screen: self.screen,
        });
    }

    fn apply_history(&mut self, action: HistoryAction) -> bool {
        let (from, to) = match action {
            HistoryAction::Undo => (&mut self.undo, &mut self.redo),
            HistoryAction::Redo => (&mut self.redo, &mut self.undo),
        };
        let Some(snapshot) = from.pop_back() else {
            return false;
        };
        to.push_back(OrderSnapshot {
            order: std::mem::replace(&mut self.order, snapshot.order),
            selected: std::mem::replace(&mut self.selected, snapshot.selected),
            screen: std::mem::replace(&mut self.screen, snapshot.screen),
        });
        self.dragged = None;
        self.move_position = self
            .selected
            .and_then(|page| self.order.iter().position(|&n| n == page))
            .map_or(0, |index| index + 1);
        true
    }

    fn history_shortcut(&self, ctx: &egui::Context) -> Option<HistoryAction> {
        ctx.input_mut(|input| {
            let (index, action) = input.events.iter().enumerate().find_map(|(index, event)| {
                let egui::Event::Key {
                    key,
                    modifiers,
                    pressed: true,
                    repeat: false,
                    ..
                } = event
                else {
                    return None;
                };
                if modifiers.alt || !(modifiers.command || modifiers.ctrl) {
                    return None;
                }
                let action = match (key, modifiers.shift) {
                    (egui::Key::Z, false) if !self.undo.is_empty() => HistoryAction::Undo,
                    (egui::Key::Z, true) | (egui::Key::Y, false) if !self.redo.is_empty() => {
                        HistoryAction::Redo
                    }
                    _ => return None,
                };
                Some((index, action))
            })?;
            input.events.remove(index);
            Some(action)
        })
    }

    fn replace_order(&mut self, order: Vec<u32>) -> bool {
        if order == self.order {
            return false;
        }
        self.remember_order();
        self.order = order;
        self.screen = 0;
        self.selected = None;
        self.dragged = None;
        self.move_position = 0;
        true
    }

    fn move_to(&mut self, page: u32, target: usize) -> bool {
        let Some(current) = self.order.iter().position(|&item| item == page) else {
            return false;
        };
        if current == target || target >= self.order.len() {
            return false;
        }
        self.remember_order();
        self.order.remove(current);
        self.order.insert(target, page);
        self.selected = Some(page);
        self.move_position = target + 1;
        self.screen = target / PER_SCREEN;
        true
    }

    fn remove_page(&mut self, page: u32) -> bool {
        if self.order.len() <= 1 {
            return false;
        }
        let Some(index) = self.order.iter().position(|&n| n == page) else {
            return false;
        };
        self.remember_order();
        self.order.remove(index);
        self.selected = None;
        self.dragged = None;
        self.move_position = 0;
        self.screen = self.screen.min((self.order.len() - 1) / PER_SCREEN);
        true
    }

    pub fn show(&mut self, ui: &mut Ui, path: &Path, pages: &mut String) -> bool {
        let before = pages.clone();
        if self.path != path {
            if !self.path.as_os_str().is_empty() {
                pages.clear();
            }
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
                            self.replace_order(order);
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
        let Some(count) = self.count else {
            if self.loading.is_some() {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Reading the page list…");
                });
            } else {
                ui.label("Use the page-number field if thumbnails cannot be loaded.");
            }
            return before != *pages;
        };

        ui.label(
            RichText::new("Drag a page onto another position, or select it to move or remove it.")
                .small()
                .color(MUTED),
        );
        let screens = self.order.len().max(1).div_ceil(PER_SCREEN);
        self.screen = self.screen.min(screens - 1);
        let keyboard_available = ui.is_enabled() && !text_input_focused(ui.ctx());
        let shortcut = if keyboard_available {
            self.history_shortcut(ui.ctx())
        } else {
            None
        };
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
            let undo = ui
                .add_enabled(!self.undo.is_empty(), egui::Button::new("Undo"))
                .on_hover_text("Undo the last page change (Ctrl / ⌘ + Z)")
                .clicked();
            let redo = ui
                .add_enabled(!self.redo.is_empty(), egui::Button::new("Redo"))
                .on_hover_text("Redo a page change (Ctrl / ⌘ + Shift + Z)")
                .clicked();
            let action = if undo {
                Some(HistoryAction::Undo)
            } else if redo {
                Some(HistoryAction::Redo)
            } else {
                shortcut
            };
            if action.is_some_and(|action| self.apply_history(action)) {
                self.write_order(pages);
            }
            if ui.button("Reset order").clicked() {
                self.replace_order((1..=count).collect());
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
        if !ui.is_enabled() {
            self.dragged = None;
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
                        keyboard_available
                            && ui
                                .ctx()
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
                        && self.remove_page(page)
                    {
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

fn text_input_focused(ctx: &egui::Context) -> bool {
    // A thumbnail or button can have focus too. Only text editing, including
    // the numerical position field's text mode, owns the history shortcuts.
    ctx.memory(|mem| mem.focused())
        .is_some_and(|id| egui::TextEdit::load_state(ctx, id).is_some())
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
    fn history_restores_move_removal_and_reset_and_branches_after_undo() {
        let natural = vec![1, 2, 3, 4];
        let mut state = Organizer {
            order: natural.clone(),
            selected: Some(1),
            ..Default::default()
        };
        assert!(!state.move_to(1, 0));
        assert!(!state.remove_page(9));
        assert!(!state.replace_order(natural.clone()));
        assert!(state.undo.is_empty());
        assert!(state.move_to(1, 2));
        assert!(state.remove_page(3));
        assert!(state.replace_order(natural.clone()));
        assert!(state.apply_history(HistoryAction::Undo));
        assert_eq!(state.order, [2, 1, 4]);
        assert!(state.apply_history(HistoryAction::Undo));
        assert_eq!(state.order, [2, 3, 1, 4]);
        assert_eq!(state.selected, Some(1));
        assert_eq!(state.move_position, 3);
        assert!(state.apply_history(HistoryAction::Undo));
        assert_eq!(state.order, natural);
        assert!(state.apply_history(HistoryAction::Redo));
        assert_eq!(state.order, [2, 3, 1, 4]);
        assert!(state.remove_page(4));
        assert!(!state.apply_history(HistoryAction::Redo));
        let mut pages = String::new();
        state.write_order(&mut pages);
        assert_eq!(pages, "2,3,1");
    }

    #[test]
    fn history_is_bounded_and_reopening_clears_both_directions() {
        let mut state = Organizer {
            path: PathBuf::from("previous.pdf"),
            count: Some(2),
            order: vec![1, 2],
            ..Default::default()
        };
        for index in 0..MAX_HISTORY * 2 {
            assert!(state.move_to(1, 1 - index % 2));
        }
        assert_eq!(state.undo.len(), MAX_HISTORY);
        for _ in 0..MAX_HISTORY {
            assert!(state.apply_history(HistoryAction::Undo));
        }
        assert!(!state.apply_history(HistoryAction::Undo));
        assert_eq!(state.redo.len(), MAX_HISTORY);
        let ctx = egui::Context::default();
        let folder = tempfile::tempdir().unwrap();
        let replacement = folder.path().join("other.pdf");
        state.open(&replacement, &ctx);
        assert_eq!(state.path, replacement);
        assert!(!state.apply_history(HistoryAction::Undo));
        assert!(!state.apply_history(HistoryAction::Redo));
        assert!(state.order.is_empty());
    }

    fn key_events(key: egui::Key, modifiers: egui::Modifiers) -> Vec<egui::Event> {
        [true, false]
            .into_iter()
            .map(|pressed| egui::Event::Key {
                key,
                physical_key: None,
                modifiers,
                pressed,
                repeat: false,
            })
            .collect()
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
            let frame = ctx.run(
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
            );
            (frame, order.clone())
        };
        let (first, _) = frame(vec![]);
        let point = |output: &egui::FullOutput, label: &str| {
            output
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Text(text) if text.galley.text() == label => {
                        Some(text.visual_bounding_rect().center())
                    }
                    _ => None,
                })
                .unwrap()
        };
        let from = point(&first, "Page 1");
        let to = point(&first, "Page 3");
        let pointer = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = frame(vec![egui::Event::PointerMoved(from), pointer(from, true)]);
        let _ = frame(vec![egui::Event::PointerMoved(to)]);
        assert_eq!(frame(vec![pointer(to, false)]).1, "2,3,1,4");
        assert_eq!(
            frame(key_events(egui::Key::Z, egui::Modifiers::CTRL)).1,
            "1,2,3,4"
        );
        assert_eq!(
            frame(key_events(
                egui::Key::Z,
                egui::Modifiers::CTRL | egui::Modifiers::SHIFT
            ))
            .1,
            "2,3,1,4"
        );
        assert_eq!(
            frame(key_events(egui::Key::ArrowLeft, egui::Modifiers::ALT)).1,
            "2,1,3,4"
        );
        for (label, expected) in [("Undo", "2,3,1,4"), ("Redo", "2,1,3,4")] {
            let (output, _) = frame(vec![]);
            let pos = point(&output, label);
            let _ = frame(vec![egui::Event::PointerMoved(pos), pointer(pos, true)]);
            assert_eq!(frame(vec![pointer(pos, false)]).1, expected);
        }
        assert_eq!(state.order, [2, 1, 3, 4]);
        assert_eq!(order, "2,1,3,4");
    }

    #[test]
    fn focused_text_edit_gets_first_use_of_undo() {
        let ctx = egui::Context::default();
        let mut state = Organizer {
            path: PathBuf::from("test.pdf"),
            count: Some(3),
            order: vec![1, 2, 3],
            error: Some("Previews are synthetic".into()),
            ..Default::default()
        };
        assert!(state.move_to(1, 2));
        let mut order = "2,3,1".to_string();
        let mut text = "Another field".to_string();
        let id = egui::Id::new("other-field");
        let mut frame = |events, focus: bool| {
            let _ = ctx.run(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        state.show(ui, Path::new("test.pdf"), &mut order);
                        let input = ui.add(egui::TextEdit::singleline(&mut text).id(id));
                        if focus {
                            input.request_focus();
                        }
                    });
                },
            );
            order.clone()
        };
        let _ = frame(vec![], true);
        assert!(text_input_focused(&ctx));
        assert_eq!(
            frame(key_events(egui::Key::Z, egui::Modifiers::CTRL), false),
            "2,3,1"
        );
        ctx.memory_mut(|mem| mem.surrender_focus(id));
        assert_eq!(
            frame(key_events(egui::Key::Z, egui::Modifiers::CTRL), false),
            "1,2,3"
        );
        assert_eq!(
            frame(key_events(egui::Key::Y, egui::Modifiers::CTRL), false),
            "2,3,1"
        );
    }
}

//! In-place PDF text controls laid over the actual page texture.
//! Coordinates are relative to the rendered page, not the window or scroll area.

use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, CursorIcon, FontId, Key, Layout, Modifiers,
    PointerButton, Pos2, Rect, Sense, Stroke, StrokeKind, TextEdit, Ui, UiBuilder, WidgetInfo,
    WidgetType,
};

use super::{ACCENT, INK, SELECTED};

const OUTLINE: Color32 = Color32::from_rgb(123, 144, 113);
const HOVER: Color32 = Color32::from_rgba_premultiplied(19, 31, 18, 36);
const DRAFT_TEXT: Color32 = super::super::gui_theme::FOREST;
const FIELD_HEIGHT: f32 = 30.0;
const HIT_PAD: f32 = 1.5;

pub(super) struct Hit {
    pub index: usize,
    /// Left/top/right/bottom in normalized, top-left page coordinates.
    pub bounds: Rect,
    /// The original visible text, or its current staged replacement.
    pub text: String,
    pub staged: bool,
}

pub(super) struct Draft {
    index: usize,
    before: String,
    replacement: String,
    focus_on_open: bool,
}

impl Draft {
    pub(super) fn text(&self) -> &str {
        &self.replacement
    }
}

pub(super) enum CanvasEvent {
    Staged { index: usize, replacement: String },
    Cancelled,
}

fn page_rect(page: Rect, bounds: Rect) -> Option<Rect> {
    if ![bounds.min.x, bounds.min.y, bounds.max.x, bounds.max.y]
        .into_iter()
        .all(f32::is_finite)
    {
        return None;
    }
    let map = |x, y| page.min + vec2(x * page.width(), y * page.height());
    let rect = Rect::from_min_max(
        map(bounds.min.x, bounds.min.y),
        map(bounds.max.x, bounds.max.y),
    )
    .intersect(page);
    (rect.width() > 0.0 && rect.height() > 0.0).then_some(rect)
}

fn pointer_target(page: Rect, visible: Rect, hits: &[Hit], point: Pos2) -> Option<(&Hit, Rect)> {
    if !visible.contains(point) {
        return None;
    }
    let mut exact = None;
    let mut padded = None;
    let mut padded_ambiguous = false;
    for hit in hits {
        let Some(text) = page_rect(page, hit.bounds) else {
            continue;
        };
        if text.contains(point) {
            if exact.is_some() {
                return None;
            }
            exact = Some((hit, text));
        } else if text.expand(HIT_PAD).contains(point) {
            padded_ambiguous |= padded.is_some();
            padded = Some((hit, text));
        }
    }
    // A neighbor's padding must never steal a click inside the actual text box.
    exact.or(if padded_ambiguous { None } else { padded })
}

pub(super) fn show(
    ui: &mut Ui,
    page: Rect,
    hits: &[Hit],
    active: &mut Option<Draft>,
    reveal: bool,
) -> Option<CanvasEvent> {
    // Escape still discards an active field after it scrolls out of view.
    if let Some(draft) = active.as_ref() {
        if ui.is_enabled() && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            let id = ui.make_persistent_id(("pdf-inline-input", draft.index));
            ui.memory_mut(|memory| memory.surrender_focus(id));
            *active = None;
            return Some(CanvasEvent::Cancelled);
        }
    }
    let visible = page.intersect(ui.clip_rect());
    if visible.width() <= 0.0 || visible.height() <= 0.0 {
        return None;
    }

    let mut opened = None;
    let mut selected = None;
    for hit in hits {
        let Some(text_rect) = page_rect(page, hit.bounds) else {
            continue;
        };
        let bounds = text_rect.expand(HIT_PAD).intersect(page);
        if !bounds.intersects(visible) {
            continue;
        }
        if active
            .as_ref()
            .is_some_and(|draft| draft.index == hit.index)
        {
            selected = Some(text_rect);
            continue;
        }

        let paint = ui.painter_at(visible);
        let id = ui.make_persistent_id(("pdf-editable-text", hit.index));
        let (hovered, focused) = if active.is_none() {
            let response = ui
                .interact(bounds, id, Sense::click())
                .on_hover_cursor(CursorIcon::Text);
            response.widget_info(|| {
                WidgetInfo::labeled(WidgetType::Button, ui.is_enabled(), &hit.text)
            });
            if response.clicked() {
                opened = if response.clicked_by(PointerButton::Primary) {
                    response
                        .interact_pointer_pos()
                        .and_then(|point| pointer_target(page, visible, hits, point))
                } else {
                    Some((hit, text_rect))
                };
            }
            (response.hovered(), response.has_focus())
        } else {
            (false, false)
        };

        if hit.staged {
            // A draft is a labelled overlay only. Original page pixels stay
            // intact; the saved PDF is re-rendered after the write.
            paint.rect_filled(bounds, 3, SELECTED);
            let font = FontId::proportional((text_rect.height() * 0.8).clamp(8.0, 18.0));
            paint.with_clip_rect(visible.intersect(bounds)).text(
                text_rect.left_center() + vec2(1.0, 0.0),
                Align2::LEFT_CENTER,
                &hit.text,
                font,
                DRAFT_TEXT,
            );
            if text_rect.width() >= 36.0 && text_rect.top() - visible.top() >= 17.0 {
                let badge =
                    Rect::from_min_size(text_rect.left_top() - vec2(0.0, 17.0), vec2(37.0, 15.0));
                paint.rect_filled(badge, 4, ACCENT);
                paint.text(
                    badge.center(),
                    Align2::CENTER_CENTER,
                    "Draft",
                    FontId::proportional(10.0),
                    Color32::WHITE,
                );
            }
        } else if hovered || focused {
            paint.rect_filled(bounds, 3, HOVER);
        }
        if hovered || focused || hit.staged || reveal {
            paint.rect_stroke(
                bounds,
                3,
                Stroke::new(
                    if focused { 2.0 } else { 1.0_f32 },
                    if focused || hovered || hit.staged {
                        ACCENT
                    } else {
                        OUTLINE
                    },
                ),
                StrokeKind::Inside,
            );
        }
    }

    if let Some((hit, text_rect)) = opened {
        *active = Some(Draft {
            index: hit.index,
            before: hit.text.clone(),
            replacement: hit.text.clone(),
            focus_on_open: true,
        });
        selected = Some(text_rect);
    }
    let draft = active.as_mut()?;
    let input_id = ui.make_persistent_id(("pdf-inline-input", draft.index));

    let bounds = selected?;
    if visible.width() < 56.0 || visible.height() < FIELD_HEIGHT {
        return None;
    }
    let available = visible.shrink(2.0);
    let gap = 3.0;
    let button = 26.0;
    let controls = (button + gap) * 2.0;
    let max_width = available.width();
    let width = (bounds.width().max(123.0) + controls).min(max_width);
    if width <= controls || available.height() < FIELD_HEIGHT {
        return None;
    }
    let x = bounds
        .left()
        .clamp(available.left(), available.right() - width);
    let y = (bounds.center().y - FIELD_HEIGHT * 0.5)
        .clamp(available.top(), available.bottom() - FIELD_HEIGHT);
    let field = Rect::from_min_size(pos2(x, y), vec2(width - controls, FIELD_HEIGHT));
    let apply = Rect::from_min_size(pos2(field.right() + gap, y + 2.0), vec2(button, button));
    let cancel = apply.translate(vec2(button + gap, 0.0));

    let paint = ui.painter_at(visible);
    paint.rect_filled(field.union(cancel).expand(3.0), 7, Color32::WHITE);
    paint.rect_stroke(
        field.expand(1.0),
        6,
        Stroke::new(1.5_f32, ACCENT),
        StrokeKind::Outside,
    );

    let was_opening = draft.focus_on_open;
    if was_opening {
        egui::text_edit::TextEditState::default().store(ui.ctx(), input_id);
        ui.memory_mut(|memory| memory.request_focus(input_id));
        draft.focus_on_open = false;
    }
    let enter = ui.is_enabled()
        && !was_opening
        && ui.memory(|memory| memory.has_focus(input_id))
        && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter));

    // Install a child on the already-allocated image. Do not advance the outer
    // layout: doing so would move the viewport or its scroll target every frame.
    let mut input_ui = ui.new_child(
        UiBuilder::new()
            .id_salt(("pdf-inline-input-ui", draft.index))
            .max_rect(field)
            .layout(Layout::top_down(Align::Min)),
    );
    input_ui.set_clip_rect(visible.intersect(field));
    input_ui.add(
        TextEdit::singleline(&mut draft.replacement)
            .id(input_id)
            .font(FontId::proportional(
                (bounds.height() * 0.85).clamp(12.0, 17.0),
            ))
            .text_color(INK)
            .frame(false)
            .margin(egui::Margin::symmetric(6, 4))
            .min_size(field.size())
            .desired_width(field.width() - 12.0)
            .vertical_align(Align::Center)
            .char_limit(draft.before.chars().count().max(256))
            .return_key(None)
            .hint_text("Empty text"),
    );

    let accepted = icon_button(ui, apply, draft.index, true);
    let rejected = icon_button(ui, cancel, draft.index, false);
    if rejected || accepted || enter {
        let draft = active.take().expect("active draft rendered just above");
        ui.memory_mut(|memory| memory.surrender_focus(input_id));
        if rejected {
            return Some(CanvasEvent::Cancelled);
        }
        if draft.before != draft.replacement {
            return Some(CanvasEvent::Staged {
                index: draft.index,
                replacement: draft.replacement,
            });
        }
    }
    None
}

fn icon_button(ui: &Ui, rect: Rect, index: usize, apply: bool) -> bool {
    let id = ui.make_persistent_id(("pdf-inline-edit-command", index, apply));
    let label = if apply {
        "Apply draft (Enter)"
    } else {
        "Discard draft (Esc)"
    };
    let response = ui
        .interact(rect, id, Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(label);
    response.widget_info(|| WidgetInfo::labeled(WidgetType::Button, ui.is_enabled(), label));

    let paint = ui.painter();
    paint.rect_filled(
        rect,
        5,
        if apply {
            ACCENT
        } else if response.has_focus() || response.hovered() {
            SELECTED
        } else {
            Color32::WHITE
        },
    );
    if response.has_focus() || response.hovered() || !apply {
        paint.rect_stroke(
            rect,
            5,
            Stroke::new(if response.has_focus() { 2.0 } else { 1.0_f32 }, OUTLINE),
            StrokeKind::Inside,
        );
    }
    let center = rect.center();
    let p = |x, y| center + vec2(x, y);
    let stroke = Stroke::new(1.7_f32, if apply { Color32::WHITE } else { INK });
    if apply {
        paint.add(egui::Shape::line(
            vec![p(-5.0, 0.0), p(-1.5, 3.5), p(5.0, -4.0)],
            stroke,
        ));
    } else {
        paint.line_segment([p(-4.0, -4.0), p(4.0, 4.0)], stroke);
        paint.line_segment([p(-4.0, 4.0), p(4.0, -4.0)], stroke);
    }
    response.clicked()
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{CentralPanel, Event, RawInput};

    fn hit(index: usize, xy: [f32; 4], text: &str) -> Hit {
        Hit {
            index,
            bounds: Rect::from_min_max(pos2(xy[0], xy[1]), pos2(xy[2], xy[3])),
            text: text.into(),
            staged: false,
        }
    }

    struct Scene {
        context: egui::Context,
        page: Rect,
        clip: Rect,
        hits: Vec<Hit>,
        active: Option<Draft>,
    }

    impl Scene {
        fn new(page: Rect, clip: Rect, hits: Vec<Hit>) -> Self {
            Self {
                context: egui::Context::default(),
                page,
                clip,
                hits,
                active: None,
            }
        }

        fn frame(&mut self, events: Vec<Event>) -> Option<CanvasEvent> {
            let mut action = None;
            let _ = self.context.run(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(640.0, 600.0))),
                    events,
                    ..Default::default()
                },
                |context| {
                    CentralPanel::default().show(context, |ui| {
                        ui.set_clip_rect(ui.clip_rect().intersect(self.clip));
                        action = show(ui, self.page, &self.hits, &mut self.active, false);
                    });
                },
            );
            action
        }

        fn click(&mut self, pos: egui::Pos2) -> Option<CanvasEvent> {
            self.frame(vec![Event::PointerMoved(pos)]);
            let pointer = |pressed| Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            };
            self.frame(vec![pointer(true)]);
            self.frame(vec![pointer(false)])
        }
    }

    fn key(key: Key) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    #[test]
    fn page_pointer_opens_focused_inline_field_and_enter_stages_value() {
        let page = Rect::from_min_size(pos2(112.0, 60.0), vec2(400.0, 500.0));
        let target = hit(3, [0.22, 0.30, 0.63, 0.34], "Balance");
        let point = page_rect(page, target.bounds).unwrap().center();
        let mut scene = Scene::new(page, page, vec![target]);
        assert!(scene.click(point).is_none());
        assert_eq!(scene.active.as_ref().unwrap().index, 3);

        assert!(scene.frame(vec![Event::Text("!".into())]).is_none());
        assert_eq!(scene.active.as_ref().unwrap().replacement, "Balance!");
        assert!(matches!(
            scene.frame(vec![key(Key::Enter)]),
            Some(CanvasEvent::Staged { index: 3, replacement }) if replacement == "Balance!"
        ));
        assert!(scene.active.is_none());
        assert_eq!(scene.hits[0].text, "Balance");
    }

    #[test]
    fn scrolling_clips_text_hit_boxes_and_escape_discards_the_draft() {
        let page = Rect::from_min_size(pos2(120.0, -240.0), vec2(420.0, 840.0));
        let clip = Rect::from_min_max(pos2(120.0, 110.0), pos2(540.0, 470.0));
        let clipped = hit(0, [0.10, 0.30, 0.65, 0.33], "Above the visible viewport");
        let visible = hit(8, [0.28, 0.58, 0.70, 0.62], "Visible after scrolling");
        let clipped_point = page_rect(page, clipped.bounds).unwrap().center();
        let visible_point = page_rect(page, visible.bounds).unwrap().center();
        let mut scene = Scene::new(page, clip, vec![clipped, visible]);
        assert!(scene.click(clipped_point).is_none());
        assert!(scene.active.is_none());
        assert!(scene.click(visible_point).is_none());
        assert_eq!(scene.active.as_ref().unwrap().index, 8);

        scene.frame(vec![Event::Text("!".into())]);
        // The page has moved again while the edit is open. Escape remains a
        // reliable way to discard the focused edit even when its span is clipped.
        scene.page = page.translate(vec2(0.0, -200.0));
        assert!(matches!(
            scene.frame(vec![key(Key::Escape)]),
            Some(CanvasEvent::Cancelled)
        ));
        assert!(scene.active.is_none());
        assert_eq!(scene.hits[1].text, "Visible after scrolling");
    }

    #[test]
    fn rejects_empty_or_nonfinite_geometry() {
        let page = Rect::from_min_size(pos2(47.0, 51.0), vec2(371.0, 488.0));
        assert!(page_rect(page, Rect::from_min_max(pos2(-0.2, 0.1), pos2(-0.1, 0.2))).is_none());
        assert!(page_rect(
            page,
            Rect::from_min_max(pos2(f32::NAN, 0.1), pos2(0.9, 0.2))
        )
        .is_none());
    }

    #[test]
    fn pointer_does_not_choose_an_ambiguous_expanded_span() {
        let page = Rect::from_min_size(pos2(112.0, 60.0), vec2(400.0, 500.0));
        let left = hit(2, [0.20, 0.30, 0.50, 0.34], "First");
        let right = hit(9, [0.5025, 0.30, 0.70, 0.34], "Second");
        let mut scene = Scene::new(page, page, vec![left, right]);
        assert!(scene.click(pos2(312.5, 220.0)).is_none());
        assert!(scene.active.is_none());
        assert!(scene.click(pos2(311.75, 220.0)).is_none());
        assert_eq!(scene.active.as_ref().unwrap().index, 2);
    }
}

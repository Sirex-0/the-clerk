//! Compact document tool categories. Each icon has a visible label and a
//! real, keyboard-focusable command. Selecting one never runs an operation.
use eframe::egui::{
    self, pos2, vec2, Align2, Color32, FontId, Frame, Pos2, Rect, Sense, Stroke, StrokeKind, Ui,
};

use super::{choose_inline_edit, tool_tab, Clerk, Tab, Tool, ACCENT, INK, LINE, MUTED, SELECTED};

pub(super) const WIDTH: f32 = 80.0;
const HEIGHT: f32 = 43.0;

#[derive(Clone, Copy)]
enum Entry {
    Home,
    Group(Tab, Tool),
}

const ENTRIES: &[(&str, &str, Entry)] = &[
    ("Home", "Return to the dashboard", Entry::Home),
    (
        "Edit",
        "Edit text, find and replace, watermark, or stamp a typed signature",
        Entry::Group(Tab::Edit, Tool::Replace),
    ),
    (
        "Organize",
        "Reorder, rotate, crop, number, or merge pages",
        Entry::Group(Tab::Organize, Tool::Select),
    ),
    (
        "Convert",
        "Export to Word, Excel, PowerPoint, JPG, or HTML",
        Entry::Group(Tab::Convert, Tool::Word),
    ),
    (
        "View",
        "Inspect pages without editing",
        Entry::Group(Tab::View, Tool::Replace),
    ),
    (
        "Protect",
        "Protect, unlock, or redact a copy",
        Entry::Group(Tab::Protect, Tool::Protect),
    ),
    (
        "Tools",
        "Optimize, OCR, compare, merge, and batch",
        Entry::Group(Tab::Tools, Tool::Optimize),
    ),
];

fn draw_icon(painter: &egui::Painter, entry: Entry, center: Pos2, color: Color32) {
    let p = |x: f32, y: f32| center + vec2(x, y);
    let s = Stroke::new(1.55_f32, color);
    let line = |x: f32, y: f32, x2: f32, y2: f32| {
        painter.line_segment([p(x, y), p(x2, y2)], s);
    };
    let outlined = |x: f32, y: f32, w: f32, h: f32, radius: f32| {
        painter.rect_stroke(
            Rect::from_min_size(p(x, y), vec2(w, h)),
            radius,
            s,
            StrokeKind::Inside,
        );
    };
    match entry {
        Entry::Home => {
            painter.add(egui::Shape::line(
                vec![p(-9.0, -1.0), p(0.0, -9.0), p(9.0, -1.0)],
                s,
            ));
            painter.add(egui::Shape::line(
                vec![
                    p(-6.5, -3.0),
                    p(-6.5, 8.5),
                    p(-2.5, 8.5),
                    p(-2.5, 2.5),
                    p(2.5, 2.5),
                    p(2.5, 8.5),
                    p(6.5, 8.5),
                    p(6.5, -3.0),
                ],
                s,
            ));
        }
        Entry::Group(Tab::Edit, _) => {
            outlined(-8.5, -8.5, 13.0, 16.0, 2.0);
            line(-5.5, -3.8, 0.5, -3.8);
            painter.add(egui::Shape::closed_line(
                vec![
                    p(-2.0, 7.3),
                    p(-1.2, 2.7),
                    p(6.8, -5.3),
                    p(9.7, -2.4),
                    p(1.7, 5.6),
                ],
                s,
            ));
        }
        Entry::Group(Tab::Organize, _) => {
            outlined(-8.5, -8.0, 8.0, 15.5, 2.0);
            outlined(1.0, -8.0, 8.0, 15.5, 2.0);
            line(-6.0, -3.0, -3.0, -3.0);
            line(3.5, -3.0, 6.5, -3.0);
        }
        Entry::Group(Tab::Convert, _) => {
            outlined(-8.5, -8.0, 10.5, 15.5, 2.0);
            line(-5.5, -3.5, -1.0, -3.5);
            line(-2.0, 2.0, 8.5, 2.0);
            line(4.8, -1.8, 8.5, 2.0);
            line(4.8, 5.8, 8.5, 2.0);
        }
        Entry::Group(Tab::View, _) => {
            painter.add(egui::Shape::closed_line(
                vec![
                    p(-9.0, 0.0),
                    p(-5.0, -3.9),
                    p(0.0, -5.0),
                    p(5.0, -3.9),
                    p(9.0, 0.0),
                    p(5.0, 3.9),
                    p(0.0, 5.0),
                    p(-5.0, 3.9),
                ],
                s,
            ));
            painter.circle_stroke(center, 2.3, s);
        }
        Entry::Group(Tab::Protect, _) => {
            painter.add(egui::Shape::closed_line(
                vec![
                    p(-7.0, -5.0),
                    p(0.0, -8.7),
                    p(7.0, -5.0),
                    p(6.0, 3.6),
                    p(0.0, 8.8),
                    p(-6.0, 3.6),
                ],
                s,
            ));
            painter.add(egui::Shape::line(
                vec![p(-3.2, 0.8), p(-0.8, 3.0), p(3.8, -2.1)],
                s,
            ));
        }
        Entry::Group(Tab::Tools, _) => {
            for y in [-5.3, 0.0, 5.3] {
                line(-8.0, y, 8.0, y);
            }
            for (x, y) in [(-4.0, -5.3), (3.0, 0.0), (-1.5, 5.3)] {
                painter.circle_filled(p(x, y), 2.1, color);
            }
        }
    }
}

pub(super) fn show(app: &mut Clerk, ui: &mut Ui) {
    let current = if app.edit_workspace.viewing() {
        Tab::View
    } else {
        tool_tab(app.job.tool).unwrap_or(Tab::Edit)
    };
    let available = !app.edit_workspace.inline.has_field() && app.worker.is_none();
    let mut choice = None;
    Frame::new()
        .fill(Color32::WHITE)
        .stroke(Stroke::new(1.0_f32, LINE))
        .corner_radius(9)
        .inner_margin(egui::Margin::same(4))
        .show(ui, |ui| {
            ui.set_min_width(WIDTH - 8.0);
            ui.spacing_mut().item_spacing.y = 2.0;
            for &(label, description, entry) in ENTRIES {
                let selected = matches!(entry, Entry::Group(tab, _) if tab == current);
                let reply = ui
                    .add_enabled_ui(available, |ui| {
                        let (rect, reply) =
                            ui.allocate_exact_size(vec2(WIDTH - 8.0, HEIGHT), Sense::click());
                        reply.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::SelectableLabel,
                                available,
                                selected,
                                label,
                            )
                        });
                        let painter = ui.painter_at(rect);
                        let focused = reply.has_focus();
                        if reply.hovered() || selected || focused {
                            painter.rect_filled(rect, 6, SELECTED);
                        }
                        if focused {
                            painter.rect_stroke(
                                rect,
                                6,
                                Stroke::new(1.5_f32, ACCENT),
                                StrokeKind::Inside,
                            );
                        }
                        let color = if selected || focused {
                            ACCENT
                        } else if available {
                            INK
                        } else {
                            MUTED
                        };
                        draw_icon(
                            &painter,
                            entry,
                            pos2(rect.center().x, rect.top() + 14.0),
                            color,
                        );
                        painter.text(
                            pos2(rect.center().x, rect.top() + 33.0),
                            Align2::CENTER_CENTER,
                            label,
                            FontId::proportional(11.5),
                            color,
                        );
                        reply
                    })
                    .inner;
                if reply
                    .on_hover_text(description)
                    .on_disabled_hover_text(
                        "Apply or cancel the current draft before switching tools.",
                    )
                    .clicked()
                    && !selected
                {
                    choice = Some(entry);
                }
            }
        });

    match choice {
        Some(Entry::Home) => {
            app.edit_workspace.tool_search.close(ui.ctx());
            app.go_home();
        }
        Some(Entry::Group(Tab::View, _)) => {
            app.edit_workspace.viewing = true;
        }
        Some(Entry::Group(tab, default_tool)) => {
            app.edit_workspace.leave_view();
            // Returning from View within one tool group keeps source and draft.
            if tool_tab(app.job.tool) != Some(tab) {
                if tab == Tab::Edit {
                    choose_inline_edit(app);
                } else {
                    app.choose_tool(default_tool);
                }
            }
        }
        None => {}
    }
}

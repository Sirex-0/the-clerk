//! Compact document tool categories. Each icon has a visible label and a
//! real, keyboard-focusable command. Selecting one never runs an operation.
use eframe::egui::{
    self, pos2, vec2, Align2, Color32, FontId, Frame, Pos2, Rect, Sense, Stroke, StrokeKind, Ui,
};

use super::{
    choose_inline_edit, choose_pdf_tool, tool_tab, Clerk, Tab, Tool, ACCENT, INK, LINE, MUTED,
    PAPER, SELECTED,
};

const FULL_WIDTH: f32 = 158.0;
const COMPACT_WIDTH: f32 = 73.0;
const HEIGHT: f32 = 39.0;

pub(super) fn width(available: f32) -> f32 {
    if available >= 950.0 {
        FULL_WIDTH
    } else {
        COMPACT_WIDTH
    }
}

#[derive(Clone, Copy)]
enum Entry {
    Home,
    Group(Tab, Tool),
    Action(Tool),
}

const ENTRIES: &[(&str, &str, &str, Entry)] = &[
    ("Home", "Home", "Return to the dashboard", Entry::Home),
    (
        "Edit PDF",
        "Edit",
        "Edit text, find and replace, watermark, or stamp a typed signature",
        Entry::Group(Tab::Edit, Tool::Replace),
    ),
    (
        "Organize pages",
        "Organize",
        "Reorder, rotate, crop, number, or merge pages",
        Entry::Group(Tab::Organize, Tool::Select),
    ),
    (
        "Convert",
        "Convert",
        "Export to Word, Excel, PowerPoint, JPG, or HTML",
        Entry::Group(Tab::Convert, Tool::Word),
    ),
    (
        "View",
        "View",
        "Inspect pages without editing",
        Entry::Group(Tab::View, Tool::Replace),
    ),
    (
        "Protect PDF",
        "Protect",
        "Protect, unlock, or redact a copy",
        Entry::Group(Tab::Protect, Tool::Protect),
    ),
    (
        "More tools",
        "Tools",
        "Optimize, OCR, compare, merge, and batch",
        Entry::Group(Tab::Tools, Tool::Optimize),
    ),
    (
        "Fill & sign",
        "Sign",
        "Stamp a typed signature on a copy",
        Entry::Action(Tool::Signature),
    ),
    (
        "Combine PDFs",
        "Combine",
        "Combine this document with other PDFs",
        Entry::Action(Tool::Merge),
    ),
    (
        "Compress PDF",
        "Compress",
        "Optimize a copy without changing the original",
        Entry::Action(Tool::Optimize),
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
        Entry::Action(Tool::Signature) => {
            painter.add(egui::Shape::line(
                vec![
                    p(-8.0, 2.0),
                    p(-3.5, -6.0),
                    p(-1.5, 5.0),
                    p(1.5, 0.5),
                    p(4.0, 3.1),
                    p(8.0, 0.0),
                ],
                s,
            ));
            line(-8.0, 7.0, 8.0, 7.0);
        }
        Entry::Action(Tool::Merge) => {
            outlined(-8.0, -7.5, 11.0, 12.5, 2.0);
            outlined(-2.0, -3.5, 10.5, 12.5, 2.0);
        }
        Entry::Action(_) => {
            outlined(-8.0, -8.0, 16.0, 16.0, 2.0);
            line(-5.0, -5.0, 5.0, 5.0);
            line(-5.0, 5.0, 5.0, -5.0);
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

pub(super) fn show(app: &mut Clerk, ui: &mut Ui, width: f32, height: f32) {
    let full = width >= FULL_WIDTH;
    let current = if app.edit_workspace.viewing() {
        Tab::View
    } else {
        tool_tab(app.job.tool).unwrap_or(Tab::Edit)
    };
    let available = !app.edit_workspace.inline.has_field() && app.worker.is_none();
    let mut choice = None;
    Frame::new()
        .fill(PAPER)
        .stroke(Stroke::new(1.0_f32, LINE))
        .inner_margin(egui::Margin::symmetric(6, 11))
        .show(ui, |ui| {
            let content_width = width - 14.0;
            ui.set_width(content_width);
            ui.set_min_height((height - 24.0).max(100.0));
            egui::ScrollArea::vertical()
                .id_salt("clerk-editor-tool-rail")
                .auto_shrink([false, false])
                .max_height((height - 24.0).max(100.0))
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    for &(long, short, description, entry) in ENTRIES {
                        let label = if full { long } else { short };
                        let selected = match entry {
                            Entry::Group(tab, _) => tab == current,
                            Entry::Action(tool) => {
                                !app.edit_workspace.viewing() && app.job.tool == tool
                            }
                            Entry::Home => false,
                        };
                        let reply = ui
                            .add_enabled_ui(available, |ui| {
                                let (rect, reply) = ui.allocate_exact_size(
                                    vec2(content_width - 2.0, HEIGHT),
                                    Sense::click(),
                                );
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
                                let (icon_pos, label_pos, align, font_size) = if full {
                                    (
                                        pos2(rect.left() + 17.0, rect.center().y),
                                        pos2(rect.left() + 34.0, rect.center().y),
                                        Align2::LEFT_CENTER,
                                        13.5,
                                    )
                                } else {
                                    (
                                        pos2(rect.center().x, rect.top() + 12.0),
                                        pos2(rect.center().x, rect.top() + 28.0),
                                        Align2::CENTER_CENTER,
                                        10.5,
                                    )
                                };
                                draw_icon(&painter, entry, icon_pos, color);
                                painter.text(
                                    label_pos,
                                    align,
                                    label,
                                    FontId::proportional(font_size),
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
        });

    match choice {
        Some(Entry::Home) => {
            app.edit_workspace.tool_search.close(ui.ctx());
            app.go_home();
        }
        Some(Entry::Action(tool)) => choose_pdf_tool(app, tool),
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

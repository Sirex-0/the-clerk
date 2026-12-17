use eframe::egui::{self, vec2, Color32, FontId, Frame, RichText, Stroke, StrokeKind, Ui};

use super::{open_shortcut, primary, Clerk, Surface, Tool, ACCENT, ERROR, INK, LINE, MUTED};

const DROP_FILL: Color32 = Color32::from_rgb(239, 245, 255);
const DROP_HOVER: Color32 = Color32::from_rgb(228, 238, 255);
const DROP_OUTLINE: Color32 = Color32::from_rgb(185, 205, 240);
const QUICK_TILE_HEIGHT: f32 = 46.0;

fn drop_icon(ui: &mut Ui) {
    let (tile, _) = ui.allocate_exact_size(vec2(50.0, 50.0), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(tile, 12, Color32::WHITE);
    let p = |x, y| tile.min + vec2(x, y);
    let line = Stroke::new(1.7_f32, ACCENT);
    painter.rect_stroke(
        egui::Rect::from_min_max(p(16.0, 9.0), p(34.0, 33.0)),
        3,
        line,
        StrokeKind::Inside,
    );
    for (y, length) in [(16.0, 9.0), (22.0, 9.0), (28.0, 6.0)] {
        painter.line_segment([p(20.0, y), p(20.0 + length, y)], line);
    }
    painter.add(egui::Shape::line(
        vec![p(12.0, 32.0), p(12.0, 40.0), p(38.0, 40.0), p(38.0, 32.0)],
        line,
    ));
}

fn quick_tile(ui: &mut Ui, tool: Tool, label: &str, idle: bool) -> egui::Response {
    let ink = if tool == Tool::Replace { ACCENT } else { INK };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::proportional(15.0), ink);
    let sense = if idle {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(
        vec2((galley.size().x + 61.0).max(112.0), QUICK_TILE_HEIGHT),
        sense,
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, idle, label));
    let active = response.hovered() || response.has_focus();
    let painter = ui.painter();
    painter.rect(
        rect,
        9,
        if active { DROP_FILL } else { Color32::WHITE },
        Stroke::new(
            if response.has_focus() {
                2.0_f32
            } else {
                1.0_f32
            },
            if active { ACCENT } else { LINE },
        ),
        StrokeKind::Inside,
    );
    let badge = egui::Rect::from_min_size(rect.min + vec2(10.0, 10.0), vec2(26.0, 26.0));
    painter.rect_filled(badge, 7, if active { Color32::WHITE } else { DROP_FILL });
    let p = |x: f32, y: f32| badge.min + vec2(2.0 + 1.1 * x, 2.0 + 1.1 * y);
    let stroke = Stroke::new(1.5_f32, ACCENT);
    for &(x, y, u, v) in match tool {
        Tool::Replace => &[
            (4., 4., 12., 4.),
            (4., 4., 4., 16.),
            (4., 16., 13., 16.),
            (7., 13., 15., 5.),
        ][..],
        Tool::Word => &[
            (4., 4., 4., 16.),
            (4., 4., 10., 4.),
            (7., 10., 16., 10.),
            (13., 7., 16., 10.),
            (13., 13., 16., 10.),
        ],
        Tool::Select => &[
            (4., 5., 4., 15.),
            (8., 5., 8., 15.),
            (12., 5., 12., 15.),
            (16., 5., 16., 15.),
            (4., 5., 8., 5.),
            (12., 5., 16., 5.),
        ],
        Tool::Ocr => &[
            (4., 4., 8., 4.),
            (4., 4., 4., 8.),
            (16., 16., 12., 16.),
            (16., 16., 16., 12.),
            (6., 10., 14., 10.),
        ],
        _ => &[
            (10., 3., 10., 8.),
            (8., 6., 10., 8.),
            (12., 6., 10., 8.),
            (10., 17., 10., 12.),
            (8., 14., 10., 12.),
            (12., 14., 10., 12.),
        ],
    } {
        painter.line_segment([p(x, y), p(u, v)], stroke);
    }
    painter.galley(
        egui::pos2(rect.left() + 46.0, rect.center().y - galley.size().y * 0.5),
        galley,
        ink,
    );
    response
}

pub(super) fn show(app: &mut Clerk, ui: &mut Ui, idle: bool) {
    ui.horizontal(|ui| {
        ui.label(RichText::new("Home").size(29.0).strong().color(INK));
        if !app.job.inputs.is_empty() {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(idle, egui::Button::new("Resume current task"))
                    .clicked()
                {
                    app.surface = Surface::Workspace;
                }
            });
        }
    });
    ui.add_space(12.0);

    let hovering = ui.ctx().input(|input| !input.raw.hovered_files.is_empty());
    let mut open = false;
    Frame::new()
        .fill(if hovering { DROP_HOVER } else { DROP_FILL })
        .stroke(Stroke::new(
            1.0_f32,
            if hovering { ACCENT } else { DROP_OUTLINE },
        ))
        .corner_radius(12)
        .inner_margin(18)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let available = ui.available_width();
            let wide = available >= 410.0;
            let description_width = (available - if wide { 212.0 } else { 65.0 }).max(80.0);
            ui.horizontal(|ui| {
                drop_icon(ui);
                ui.add_space(3.0);
                ui.allocate_ui_with_layout(
                    vec2(description_width, 0.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(description_width);
                        ui.label(
                            RichText::new("Drop a PDF here")
                                .size(20.0)
                                .strong()
                                .color(INK),
                        );
                        ui.label(RichText::new("Open directly in the editor.").color(MUTED));
                    },
                );
                if wide {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        open = primary(ui, "Open PDF", idle)
                            .on_hover_text(open_shortcut())
                            .clicked();
                    });
                }
            });
            if !wide {
                ui.add_space(6.0);
                open = primary(ui, "Open PDF", idle)
                    .on_hover_text(open_shortcut())
                    .clicked();
            }
        });
    if open {
        app.pick_pdf_to_edit();
        if app.surface != Surface::Home {
            return;
        }
    }

    if let Some(Err(error)) = &app.status {
        ui.add_space(8.0);
        Frame::new()
            .fill(Color32::from_rgb(255, 241, 241))
            .corner_radius(8)
            .inner_margin(10)
            .show(ui, |ui| {
                ui.colored_label(ERROR, format!("{error:#}"));
            });
    }
    ui.add_space(16.0);
    ui.label(RichText::new("Quick tools").size(17.0).strong().color(INK));
    ui.add_space(3.0);
    let mut choice = None;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(9.0, 8.0);
        for (tool, label, hint) in [
            (Tool::Replace, "Edit PDF", "Open a document in the editor"),
            (
                Tool::Word,
                "Convert",
                "Export PDF to Word, images, and more",
            ),
            (
                Tool::Select,
                "Organize",
                "Reorder, extract, or remove pages",
            ),
            (Tool::Ocr, "OCR", "Make a scanned PDF searchable"),
            (Tool::Optimize, "Compress", "Optimize a PDF copy"),
        ] {
            if quick_tile(ui, tool, label, idle)
                .on_hover_text(hint)
                .clicked()
            {
                choice = Some(tool);
            }
        }
    });
    if let Some(tool) = choice {
        if tool == Tool::Replace {
            app.pick_pdf_to_edit();
        } else {
            app.choose_tool(tool);
        }
        if app.surface != Surface::Home {
            return;
        }
    }
    ui.add_space(19.0);
    app.recents.home_section(ui, idle);
}

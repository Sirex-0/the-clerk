//! Local-only dashboard: starting actions, the existing recent-path store and
//! shortcuts to supported tools. No account, network calls or drive indexing.

use std::path::{Path, PathBuf};

use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, FontFamily, FontId, Frame, Layout, Rect, RichText,
    Sense, Stroke, StrokeKind, TextureHandle, Ui, WidgetInfo, WidgetType,
};

use super::gui_theme::{FOREST, FOREST_HOVER, HOVER, IVORY, SAGE, SURFACE};
use super::{clerk_icon, open_shortcut, Clerk, Surface, Tool, ACCENT, ERROR, INK, LINE, MUTED};

mod icons;
use icons::Icon;

const ART: &[u8] = include_bytes!("../../../assets/home-landscape.png");

#[derive(Default)]
pub(super) struct State {
    art: Option<TextureHandle>,
    folders: bool,
}

#[derive(Clone, Copy)]
enum Action {
    Open,
    Edit,
    Create,
    Start(Tool),
}

const ACTIONS: &[(Icon, &str, &str, Action)] = &[
    (
        Icon::Open,
        "Open PDF",
        "Browse and open a file",
        Action::Open,
    ),
    (Icon::Edit, "Edit PDF", "Change text or pages", Action::Edit),
    (
        Icon::Create,
        "Create PDF",
        "From local files",
        Action::Create,
    ),
    (
        Icon::Merge,
        "Combine PDFs",
        "Merge multiple files",
        Action::Start(Tool::Merge),
    ),
    (
        Icon::Compress,
        "Compress PDF",
        "Reduce file size",
        Action::Start(Tool::Optimize),
    ),
];

fn card<R>(ui: &mut Ui, inside: impl FnOnce(&mut Ui) -> R) -> R {
    Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0_f32, LINE))
        .corner_radius(13)
        .inner_margin(14)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            inside(ui)
        })
        .inner
}

fn heading(ui: &mut Ui, icon: Icon, title: &str) {
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(vec2(22.0, 22.0), Sense::hover());
        icons::paint(ui.painter(), icon, rect.center(), 22.0, FOREST);
        ui.label(RichText::new(title).size(17.0).strong().color(INK));
    });
}

fn editorial(ui: &Ui, size: f32) -> FontId {
    let family = FontFamily::Name("clerk-editorial".into());
    if ui.fonts(|fonts| fonts.families().contains(&family)) {
        the_clerk::ui_font::editorial(size)
    } else {
        FontId::proportional(size)
    }
}

fn hero(app: &mut Clerk, ui: &mut Ui, idle: bool) {
    let width = ui.available_width();
    let height = if width >= 640.0 { 158.0 } else { 112.0 };
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 12, IVORY);
    if app.home.art.is_none() {
        if let Ok(raster) = image::load_from_memory_with_format(ART, image::ImageFormat::Png) {
            let rgba = raster.into_rgba8();
            app.home.art = Some(ui.ctx().load_texture(
                "Clerk local landscape",
                egui::ColorImage::from_rgba_unmultiplied(
                    [rgba.width() as usize, rgba.height() as usize],
                    rgba.as_raw(),
                ),
                egui::TextureOptions::LINEAR,
            ));
        }
    }
    if let Some(art) = &app.home.art {
        let art_width = (width * if width >= 640.0 { 0.84 } else { 0.91 })
            .min(height * art.aspect_ratio() * 1.45);
        let dest = Rect::from_min_size(
            pos2(rect.right() - art_width, rect.top()),
            vec2(art_width, height),
        );
        painter.image(
            art.id(),
            dest,
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        if width < 600.0 {
            // Keep the text column calm when the available canvas is narrow.
            let mut wash = egui::Mesh::default();
            let left = rect.left() + width * 0.45;
            let right = rect.left() + width * 0.79;
            wash.colored_vertex(pos2(left, rect.top()), IVORY);
            wash.colored_vertex(pos2(right, rect.top()), Color32::TRANSPARENT);
            wash.colored_vertex(pos2(right, rect.bottom()), Color32::TRANSPARENT);
            wash.colored_vertex(pos2(left, rect.bottom()), IVORY);
            wash.add_triangle(0, 1, 2);
            wash.add_triangle(0, 2, 3);
            painter.add(egui::Shape::mesh(wash));
        }
    }
    let hovering = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());
    if hovering {
        painter.rect_stroke(rect, 11, Stroke::new(2.0_f32, FOREST), StrokeKind::Inside);
    }
    painter.text(
        rect.min + vec2(8.0, if width >= 640.0 { 29.0 } else { 17.0 }),
        Align2::LEFT_TOP,
        "Welcome back",
        editorial(ui, if width >= 640.0 { 39.0 } else { 30.0 }),
        FOREST,
    );
    let caption = if hovering && idle {
        "Drop a PDF to open it here."
    } else {
        "Your local PDF workspace. Private and offline."
    };
    painter.text(
        rect.min + vec2(9.0, if width >= 640.0 { 84.0 } else { 59.0 }),
        Align2::LEFT_TOP,
        caption,
        FontId::proportional(if width >= 640.0 { 15.0 } else { 12.0 }),
        INK,
    );
}

fn one_line(ui: &Ui, text: &str, pos: egui::Pos2, max_width: f32, size: f32, color: Color32) {
    let mut job = egui::text::LayoutJob::simple(
        text.into(),
        FontId::proportional(size),
        color,
        max_width.max(1.0),
    );
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    ui.painter()
        .galley(pos, ui.painter().layout_job(job), color);
}

fn tile(
    ui: &mut Ui,
    entry: (Icon, &str, &str, Action),
    width: f32,
    compact: bool,
    idle: bool,
) -> egui::Response {
    let (icon, title, subtitle, action) = entry;
    let primary = matches!(action, Action::Open);
    let (rect, response) = ui.allocate_exact_size(
        vec2(width, if compact { 90.0 } else { 112.0 }),
        if idle { Sense::click() } else { Sense::hover() },
    );
    response.widget_info(|| WidgetInfo::labeled(WidgetType::Button, idle, title));
    let hover = response.hovered();
    let focus = response.has_focus();
    let painter = ui.painter();
    let color = if primary && idle {
        Color32::WHITE
    } else if idle {
        INK
    } else {
        MUTED
    };
    painter.rect(
        rect,
        12,
        if primary && idle {
            if hover {
                FOREST_HOVER
            } else {
                FOREST
            }
        } else if hover {
            HOVER
        } else {
            SURFACE
        },
        Stroke::new(
            if focus { 2.0_f32 } else { 1.0_f32 },
            if focus && primary {
                SAGE
            } else if focus || hover {
                FOREST
            } else {
                LINE
            },
        ),
        StrokeKind::Inside,
    );
    icons::paint(
        painter,
        icon,
        rect.min + vec2(25.0, if compact { 24.0 } else { 29.0 }),
        if compact { 21.0 } else { 24.0 },
        if primary && idle {
            Color32::WHITE
        } else {
            FOREST
        },
    );
    one_line(
        ui,
        title,
        rect.min + vec2(13.0, if compact { 45.0 } else { 55.0 }),
        width - 24.0,
        if compact { 13.5 } else { 15.5 },
        color,
    );
    one_line(
        ui,
        subtitle,
        rect.min + vec2(13.0, if compact { 64.0 } else { 79.0 }),
        width - 24.0,
        if compact { 10.5 } else { 11.5 },
        if primary && idle {
            Color32::WHITE
        } else {
            MUTED
        },
    );
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn create_menu(ui: &Ui, anchor: &egui::Response) -> Option<Tool> {
    let id = anchor.id.with("create-pdf-options");
    if anchor.clicked() {
        ui.memory_mut(|memory| memory.toggle_popup(id));
    }
    let selected = egui::popup::popup_below_widget(
        ui,
        id,
        anchor,
        egui::popup::PopupCloseBehavior::CloseOnClickOutside,
        |ui| {
            ui.label(RichText::new("Create PDF from").strong());
            [
                (Tool::FromJpg, "JPEG images"),
                (Tool::FromOffice, "Office document"),
                (Tool::FromHtml, "HTML file"),
            ]
            .into_iter()
            .find_map(|(tool, label)| ui.button(label).clicked().then_some(tool))
        },
    )
    .flatten();
    if selected.is_some() {
        ui.memory_mut(|memory| memory.close_popup());
    }
    selected
}

fn main_tiles(ui: &mut Ui, idle: bool) -> Option<Action> {
    let width = ui.available_width();
    let gap = ui.spacing().item_spacing.x;
    // Preserve complete labels when the rail or DPI leaves less room than
    // the window width suggests. Only use the five-across design if the
    // actual font can fit, including tile padding and rounding.
    let longest = ACTIONS
        .iter()
        .map(|&(_, label, _, _)| {
            ui.painter()
                .layout_no_wrap(label.into(), FontId::proportional(15.5), INK)
                .size()
                .x
        })
        .fold(0.0_f32, f32::max);
    let wide_tile = (longest.ceil() + 29.0).max(140.0);
    let columns = if width >= 5.0 * wide_tile + 4.0 * gap {
        5
    } else if width >= 395.0 {
        3
    } else {
        2
    };
    let tile_width = ((width - gap * (columns - 1) as f32) / columns as f32).floor();
    let mut selected = None;
    for row in ACTIONS.chunks(columns) {
        ui.horizontal(|ui| {
            for &(icon, label, detail, action) in row {
                let response = tile(
                    ui,
                    (icon, label, detail, action),
                    tile_width,
                    columns < 5,
                    idle,
                );
                if matches!(action, Action::Create) {
                    if let Some(tool) = create_menu(ui, &response) {
                        selected = Some(Action::Start(tool));
                    }
                } else if response
                    .on_hover_text(if matches!(action, Action::Open) {
                        open_shortcut()
                    } else {
                        detail
                    })
                    .clicked()
                {
                    selected = Some(action);
                }
            }
        });
    }
    selected
}

fn open_at(app: &mut Clerk, _folder: Option<&Path>) {
    #[cfg(test)]
    app.pick_pdf_to_edit();
    #[cfg(not(test))]
    {
        let mut dialog = rfd::FileDialog::new().add_filter("PDF document", &["pdf"]);
        if let Some(folder) = _folder {
            dialog = dialog.set_directory(folder);
        }
        if let Some(path) = dialog.pick_file() {
            app.open_pdf_for_editing(path);
        }
    }
}

fn activate(app: &mut Clerk, action: Action) {
    match action {
        Action::Open | Action::Edit => app.pick_pdf_to_edit(),
        Action::Create => {}
        Action::Start(tool) => app.choose_tool(tool),
    }
}

fn dashboard_main(app: &mut Clerk, ui: &mut Ui, idle: bool) {
    hero(app, ui, idle);
    ui.add_space(4.0);
    if let Some(action) = main_tiles(ui, idle) {
        activate(app, action);
        if app.surface != Surface::Home {
            return;
        }
    }
    if let Some(Err(error)) = &app.status {
        ui.add_space(8.0);
        ui.label(RichText::new(format!("{error:#}")).color(ERROR));
    }
    ui.add_space(14.0);
    app.recents.home_section(ui, idle);
}

fn local_files(app: &mut Clerk, ui: &mut Ui) {
    card(ui, |ui| {
        heading(ui, Icon::Local, "Local Files");
        ui.label(
            RichText::new("Stored on this device only")
                .size(12.0)
                .color(MUTED),
        );
        ui.add_space(9.0);
        ui.separator();
        let files = app.recents.entry_count();
        ui.label(
            RichText::new(format!(
                "{files} recent {}",
                if files == 1 { "file" } else { "files" }
            ))
            .color(INK),
        );
        ui.label(
            RichText::new("No accounts or cloud uploads.")
                .size(11.5)
                .color(MUTED),
        );
    });
}

fn quick_cell(ui: &mut Ui, icon: Icon, label: &str, w: f32, idle: bool) -> bool {
    let (rect, response) = ui.allocate_exact_size(
        vec2(w, if w >= 126.0 { 77.0 } else { 65.0 }),
        if idle { Sense::click() } else { Sense::hover() },
    );
    response.widget_info(|| WidgetInfo::labeled(WidgetType::Button, idle, label));
    let active = response.hovered() || response.has_focus();
    ui.painter().rect(
        rect,
        9,
        if active { SAGE } else { IVORY },
        Stroke::new(
            if response.has_focus() {
                2.0_f32
            } else {
                1.0_f32
            },
            if active { FOREST } else { LINE },
        ),
        StrokeKind::Inside,
    );
    icons::paint(
        ui.painter(),
        icon,
        rect.center_top() + vec2(0.0, 23.0),
        21.0,
        FOREST,
    );
    ui.painter_at(rect.shrink(3.0)).text(
        rect.center_bottom() - vec2(0.0, 16.0),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(if w < 116.0 { 11.0 } else { 12.0 }),
        INK,
    );
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

fn quick_tools(app: &mut Clerk, ui: &mut Ui, idle: bool) {
    let action = card(ui, |ui| {
        heading(ui, Icon::Spark, "Quick Tools");
        ui.add_space(6.0);
        let w = ((ui.available_width() - ui.spacing().item_spacing.x) / 2.0).floor();
        let mut picked = None;
        for row in [
            [
                (Icon::Reorder, "Reorder Pages", Tool::Select),
                (Icon::Rotate, "Rotate Pages", Tool::Rotate),
            ],
            [
                (Icon::Extract, "Extract Pages", Tool::Select),
                (Icon::Images, "PDF to Images", Tool::Jpg),
            ],
        ] {
            ui.horizontal(|ui| {
                for (icon, label, tool) in row {
                    if quick_cell(ui, icon, label, w, idle) {
                        picked = Some(tool);
                    }
                }
            });
        }
        picked
    });
    if let Some(tool) = action {
        app.choose_tool(tool);
    }
}

fn folder_row(ui: &mut Ui, path: &Path, idle: bool) -> bool {
    let name = path
        .file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy();
    let (rect, response) = ui.allocate_exact_size(
        vec2(ui.available_width(), 37.0),
        if idle { Sense::click() } else { Sense::hover() },
    );
    response.widget_info(|| {
        WidgetInfo::labeled(WidgetType::Button, idle, format!("Open PDF from {name}"))
    });
    if response.hovered() || response.has_focus() {
        ui.painter().rect_filled(rect, 6, SAGE);
    }
    icons::paint(
        ui.painter(),
        Icon::Folder,
        rect.left_center() + vec2(13.0, 0.0),
        19.0,
        FOREST,
    );
    one_line(
        ui,
        &name,
        rect.min + vec2(30.0, 10.0),
        rect.width() - 55.0,
        13.0,
        INK,
    );
    icons::paint(
        ui.painter(),
        Icon::Arrow,
        rect.right_center() - vec2(12.0, 0.0),
        15.0,
        MUTED,
    );
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Choose a PDF in this folder")
        .clicked()
}

fn recent_folders(app: &mut Clerk, ui: &mut Ui, idle: bool) {
    let paths = app.recents.folders();
    let mut selected = None;
    card(ui, |ui| {
        ui.horizontal(|ui| {
            heading(ui, Icon::Folder, "Recent Folders");
            if !paths.is_empty() && ui.available_width() > 49.0 {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(egui::Button::new("View all").frame(false)).clicked() {
                        app.home.folders = true;
                    }
                });
            }
        });
        ui.add_space(5.0);
        if paths.is_empty() {
            ui.label(
                RichText::new("Folders appear as you open files.")
                    .small()
                    .color(MUTED),
            );
        } else {
            for path in paths.iter().take(3) {
                if folder_row(ui, path, idle) {
                    selected = Some(path.clone());
                }
            }
        }
    });
    if let Some(folder) = selected.as_deref() {
        open_at(app, Some(folder));
    }
}

fn folder_dialog(app: &mut Clerk, ctx: &egui::Context, idle: bool) {
    if !app.home.folders {
        return;
    }
    let mut visible = true;
    let mut selected: Option<PathBuf> = None;
    let folders = app.recents.folders();
    egui::Window::new("Recent folders")
        .default_width(350.0)
        .collapsible(false)
        .open(&mut visible)
        .show(ctx, |ui| {
            ui.label(
                RichText::new("Only folders of files you have opened appear here.")
                    .small()
                    .color(MUTED),
            );
            if folders.is_empty() {
                ui.label("No recent folders.");
            }
            egui::ScrollArea::vertical()
                .max_height(300.0)
                .show(ui, |ui| {
                    for folder in &folders {
                        if folder_row(ui, folder, idle) {
                            selected = Some(folder.clone());
                        }
                    }
                });
        });
    app.home.folders = visible;
    if let Some(folder) = selected {
        app.home.folders = false;
        open_at(app, Some(&folder));
    }
}

pub(super) fn show(app: &mut Clerk, ui: &mut Ui, idle: bool) {
    let width = ui.available_width();
    let gap = 14.0;
    if width >= 812.0 {
        let rail = (width * 0.285).clamp(230.0, 378.0);
        let main = width - rail - gap;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            ui.allocate_ui_with_layout(vec2(main, 0.0), Layout::top_down(Align::Min), |ui| {
                ui.set_width(main);
                dashboard_main(app, ui, idle);
            });
            if app.surface == Surface::Home {
                ui.allocate_ui_with_layout(vec2(rail, 0.0), Layout::top_down(Align::Min), |ui| {
                    ui.set_width(rail);
                    local_files(app, ui);
                    ui.add_space(10.0);
                    quick_tools(app, ui, idle);
                    if app.surface == Surface::Home {
                        ui.add_space(10.0);
                        recent_folders(app, ui, idle);
                    }
                });
            }
        });
    } else {
        dashboard_main(app, ui, idle);
        if app.surface == Surface::Home {
            ui.add_space(10.0);
            quick_tools(app, ui, idle);
            if app.surface == Surface::Home {
                ui.add_space(8.0);
                local_files(app, ui);
                ui.add_space(8.0);
                recent_folders(app, ui, idle);
            }
        }
    }
    if app.surface == Surface::Home {
        folder_dialog(app, ui.ctx(), idle);
    }
}

fn nav_button(ui: &mut Ui, icon: Icon, label: &str, selected: bool) -> bool {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 38.0), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(WidgetType::Button, ui.is_enabled(), label));
    let active = response.hovered() || response.has_focus();
    if selected || active {
        ui.painter()
            .rect_filled(rect, 8, if selected { SAGE } else { HOVER });
    }
    if response.has_focus() {
        ui.painter()
            .rect_stroke(rect, 8, Stroke::new(1.5_f32, ACCENT), StrokeKind::Inside);
    }
    icons::paint(
        ui.painter(),
        icon,
        rect.left_center() + vec2(16.0, 0.0),
        19.0,
        FOREST,
    );
    ui.painter().text(
        rect.left_center() + vec2(34.0, 0.0),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(13.5),
        INK,
    );
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

/// Returns whether to also paint the application's full existing tool list.
pub(super) fn navigation(app: &mut Clerk, ui: &mut Ui) -> bool {
    ui.horizontal(|ui| {
        let texture = app.logo.get_or_insert_with(|| {
            let image = clerk_icon();
            ui.ctx().load_texture(
                "The Clerk logo",
                egui::ColorImage::from_rgba_unmultiplied(
                    [image.width as usize, image.height as usize],
                    &image.rgba,
                ),
                egui::TextureOptions::LINEAR,
            )
        });
        ui.image((texture.id(), vec2(30.0, 30.0)));
        ui.label(
            RichText::new("The Clerk")
                .size(23.0)
                .family(editorial(ui, 23.0).family)
                .color(FOREST),
        );
    });
    ui.add_space(14.0);
    nav_button(ui, Icon::Home, "Home", true);
    if nav_button(ui, Icon::Open, "Browse PDFs", false) {
        app.pick_pdf_to_edit();
    }
    if nav_button(ui, Icon::Clock, "Recent", false) {
        app.recents.open_history();
    }
    if nav_button(ui, Icon::Folder, "Folders", app.home.folders) {
        app.home.folders = !app.home.folders;
    }
    ui.add_space(5.0);
    ui.separator();
    if nav_button(ui, Icon::Grid, "All tools", app.home_all_tools) {
        app.home_all_tools = !app.home_all_tools;
    }
    if !app.home_all_tools {
        let available = ui.available_height();
        if available.is_finite() {
            ui.add_space((available - 46.0).max(10.0));
        } else {
            ui.add_space(14.0);
        }
        if nav_button(ui, Icon::Settings, "History settings", false) {
            app.recents.open_history();
        }
    }
    app.home_all_tools
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_tiles_keep_full_titles_at_compact_and_wide_window_sizes() {
        for (width, count) in [(900.0, 2), (1672.0, 1)] {
            let context = egui::Context::default();
            super::super::configure(&context);
            let mut app = Clerk::default();
            let output = context.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(width, 660.0))),
                    ..Default::default()
                },
                |ctx| app.show(ctx),
            );
            let mut rows = std::collections::HashSet::new();
            for &(_, title, _, _) in ACTIONS {
                let item = output
                    .shapes
                    .iter()
                    .find_map(|clipped| match &clipped.shape {
                        egui::Shape::Text(text) if text.galley.text() == title => Some(text),
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("Missing {title} at window width {width}"));
                assert!(!item.galley.elided, "{title} was clipped at width {width}");
                rows.insert(item.pos.y.round() as i32);
            }
            assert_eq!(rows.len(), count, "Unexpected action rows at width {width}");
        }
    }
}

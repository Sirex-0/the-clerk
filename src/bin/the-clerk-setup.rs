#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(not(feature = "desktop"))]
fn main() {
    eprintln!("Build The Clerk Setup with the desktop feature.");
}

#[cfg(feature = "desktop")]
fn main() -> eframe::Result {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.iter().any(|arg| arg == "--verify-bundle") {
        if args.len() != 1 {
            eprintln!("Use --verify-bundle by itself.");
            std::process::exit(2);
        }
        #[cfg(windows)]
        match the_clerk::windows_setup::verify_bundle() {
            Ok(()) => std::process::exit(0),
            Err(error) => {
                eprintln!("Setup bundle verification failed: {error:#}");
                std::process::exit(1);
            }
        }
        #[cfg(not(windows))]
        {
            eprintln!("Setup bundle verification runs on Windows.");
            std::process::exit(1);
        }
    }
    launcher::run()
}

#[cfg(feature = "desktop")]
mod launcher {
    use std::{
        path::{Path, PathBuf},
        sync::mpsc::{self, Receiver, TryRecvError},
    };

    use anyhow::{Context, Result};
    use eframe::egui::{
        self, vec2, Align, Button, Color32, Frame, Label, Layout, RichText, Stroke, Ui,
    };

    const CANVAS: Color32 = Color32::from_rgb(245, 247, 250);
    const SHEET: Color32 = Color32::WHITE;
    const INK: Color32 = Color32::from_rgb(28, 37, 51);
    const MUTED: Color32 = Color32::from_rgb(84, 95, 112);
    const BLUE: Color32 = Color32::from_rgb(28, 88, 216);
    const BLUE_HOVER: Color32 = Color32::from_rgb(22, 73, 184);
    const BLUE_ACTIVE: Color32 = Color32::from_rgb(18, 61, 145);
    const HOVER: Color32 = Color32::from_rgb(235, 242, 255);
    const SELECTED: Color32 = Color32::from_rgb(226, 237, 255);
    const DISABLED: Color32 = Color32::from_rgb(229, 233, 239);
    const LINE: Color32 = Color32::from_rgb(220, 226, 234);
    const ERROR: Color32 = Color32::from_rgb(166, 36, 58);
    const ERROR_FILL: Color32 = Color32::from_rgb(255, 241, 244);

    const SIZE: [f32; 2] = [550.0, 370.0];

    const LOGO: &[u8] = include_bytes!("../../assets/the-clerk.png");

    struct Installed {
        folder: PathBuf,
        executable: PathBuf,
        start_menu: bool,
        warnings: Vec<String>,
    }

    struct Setup {
        logo: egui::TextureHandle,
        folder: Result<PathBuf>,
        start_menu: bool,
        completed: Option<Installed>,
        worker: Option<Receiver<Result<Installed>>>,
        error: Option<String>,
    }

    #[cfg(windows)]
    fn current_install_folder() -> Result<PathBuf> {
        the_clerk::windows_setup::default_install_dir()
    }

    #[cfg(not(windows))]
    fn current_install_folder() -> Result<PathBuf> {
        anyhow::bail!("This installer runs on Windows.")
    }

    #[cfg(windows)]
    fn perform_install(start_menu: bool) -> Result<Installed> {
        // The engine validates embedded files or falls back to the legacy
        // companion layout. Do not require a payload folder in the launcher.
        // Never launch as part of install. The completion button is a separate
        // choice, and uses only the executable returned by the backend.
        let report = the_clerk::windows_setup::install(&the_clerk::windows_setup::SetupOptions {
            start_menu_shortcut: start_menu,
            launch: false,
        })?;
        Ok(Installed {
            folder: report.install_dir,
            executable: report.gui_path,
            start_menu: report.shortcut_created,
            warnings: report.warnings,
        })
    }

    #[cfg(not(windows))]
    fn perform_install(_start_menu: bool) -> Result<Installed> {
        anyhow::bail!("This installer runs on Windows.")
    }

    #[cfg(windows)]
    fn launch(executable: &Path) -> Result<()> {
        std::process::Command::new(executable)
            .spawn()
            .context("Could not open The Clerk")?;
        Ok(())
    }

    #[cfg(not(windows))]
    fn launch(_executable: &Path) -> Result<()> {
        anyhow::bail!("The installed Windows app can only open on Windows.")
    }

    fn icon() -> egui::IconData {
        let image = image::load_from_memory_with_format(LOGO, image::ImageFormat::Png)
            .expect("bundled Clerk logo is a PNG")
            .into_rgba8();
        let (width, height) = image.dimensions();
        egui::IconData {
            rgba: image.into_raw(),
            width,
            height,
        }
    }

    fn configure(ctx: &egui::Context) {
        the_clerk::ui_font::configure_inter(ctx);
        ctx.set_theme(egui::Theme::Light);
        let mut colors = egui::Visuals::light();
        colors.override_text_color = Some(INK);
        colors.panel_fill = CANVAS;
        colors.selection.bg_fill = SELECTED;
        colors.selection.stroke = Stroke::new(1.0_f32, BLUE);
        colors.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, LINE);
        colors.widgets.inactive.bg_fill = SHEET;
        colors.widgets.inactive.weak_bg_fill = SHEET;
        colors.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, LINE);
        colors.widgets.hovered.bg_fill = HOVER;
        colors.widgets.hovered.weak_bg_fill = HOVER;
        colors.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, BLUE);
        colors.widgets.active.bg_fill = SELECTED;
        colors.widgets.active.weak_bg_fill = SELECTED;
        colors.widgets.active.bg_stroke = Stroke::new(1.0_f32, BLUE);
        colors.interact_cursor = Some(egui::CursorIcon::PointingHand);
        ctx.set_visuals(colors);
        ctx.style_mut(|style| {
            style.spacing.button_padding = vec2(12.0, 7.0);
            style.spacing.item_spacing = vec2(10.0, 7.0);
            for role in [egui::TextStyle::Body, egui::TextStyle::Button] {
                style
                    .text_styles
                    .insert(role, egui::FontId::proportional(14.0));
            }
            style
                .text_styles
                .insert(egui::TextStyle::Small, egui::FontId::proportional(12.0));
        });
    }

    impl Setup {
        fn new(ctx: &egui::Context, folder: Result<PathBuf>, icon: &egui::IconData) -> Self {
            let logo = ctx.load_texture(
                "The Clerk app icon",
                egui::ColorImage::from_rgba_unmultiplied(
                    [icon.width as usize, icon.height as usize],
                    &icon.rgba,
                ),
                egui::TextureOptions::LINEAR,
            );
            Self {
                logo,
                folder,
                start_menu: false,
                completed: None,
                worker: None,
                error: None,
            }
        }

        fn start(&mut self, ctx: &egui::Context) -> Result<()> {
            if self.folder.is_err() || self.worker.is_some() || self.completed.is_some() {
                return Ok(());
            }
            let (sender, receiver) = mpsc::channel();
            let wake = ctx.clone();
            let start_menu = self.start_menu;
            std::thread::Builder::new()
                .name("clerk-install".into())
                .spawn(move || {
                    let _ = sender.send(perform_install(start_menu));
                    wake.request_repaint();
                })
                .context("Could not start setup")?;
            self.error = None;
            self.worker = Some(receiver);
            Ok(())
        }

        fn poll(&mut self, ctx: &egui::Context) {
            let Some(worker) = &self.worker else {
                return;
            };
            match worker.try_recv() {
                Ok(Ok(installed)) => {
                    self.completed = Some(installed);
                    self.error = None;
                }
                Ok(Err(error)) => self.error = Some(format!("{error:#}")),
                Err(TryRecvError::Disconnected) => {
                    self.error = Some("Setup stopped unexpectedly. Try again.".into())
                }
                Err(TryRecvError::Empty) => {
                    if ctx.input(|i| i.viewport().close_requested()) {
                        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                    }
                    return;
                }
            }
            self.worker = None;
        }

        fn banner(&self, ui: &mut Ui) {
            ui.horizontal(|ui| {
                ui.image((self.logo.id(), vec2(54.0, 54.0)));
                ui.vertical(|ui| {
                    let title = if self.completed.is_some() {
                        "The Clerk is ready"
                    } else {
                        "Set up The Clerk"
                    };
                    ui.label(RichText::new(title).size(28.0).color(INK).strong());
                    let subtitle = if self.completed.is_some() {
                        "Installed for this Windows account."
                    } else {
                        if option_env!("CLERK_SETUP_TOOLS_SHA256").is_some() {
                            "PDF and image tools with offline OCR included."
                        } else {
                            "PDF and image tools, kept on your computer."
                        }
                    };
                    ui.label(RichText::new(subtitle).color(MUTED));
                });
            });
        }

        fn location(ui: &mut Ui, path: &Path) {
            ui.label(RichText::new("Install folder").strong().color(INK));
            ui.add_space(2.0);
            ui.add(
                Label::new(
                    RichText::new(path.to_string_lossy())
                        .monospace()
                        .size(13.0)
                        .color(MUTED),
                )
                .selectable(true)
                .wrap(),
            );
        }

        fn body(&mut self, ui: &mut Ui) {
            self.banner(ui);
            ui.add_space(18.0);
            Frame::new().fill(SHEET).stroke(Stroke::new(1.0_f32, LINE)).corner_radius(12).inner_margin(18)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    if let Some(done) = &self.completed {
                        Self::location(ui, &done.folder);
                        ui.add_space(10.0);
                        ui.label(if done.start_menu {
                            "Start menu shortcut added."
                        } else {
                            "No Start menu shortcut was added."
                        });
                        for warning in &done.warnings {
                            ui.label(RichText::new(warning).small().color(MUTED));
                        }
                    } else {
                        match &self.folder {
                            Ok(path) => Self::location(ui, path),
                            Err(error) => { ui.label(RichText::new(format!("{error:#}")).color(ERROR)); }
                        }
                        ui.add_space(9.0);
                        ui.add_enabled(
                            self.worker.is_none() && self.folder.is_ok(),
                            egui::Checkbox::new(&mut self.start_menu, "Add a Start menu shortcut"),
                        );
                        ui.label(RichText::new("Installs for this Windows account only. No administrator access needed.").small().color(MUTED));
                    }
                });
            if let Some(error) = &self.error {
                ui.add_space(8.0);
                Frame::new()
                    .fill(ERROR_FILL)
                    .corner_radius(7)
                    .inner_margin(10)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(RichText::new(error).color(ERROR));
                    });
            }
        }

        fn footer(&mut self, ui: &mut Ui) {
            if self.worker.is_some() {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Installing for this account…");
                });
                return;
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if let Some(done) = &self.completed {
                    if primary(ui, "Open The Clerk", true).clicked() {
                        if let Err(error) = launch(&done.executable) {
                            self.error = Some(format!("{error:#}"));
                        } else {
                            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    }
                    if ui.button("Done").clicked() {
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                } else {
                    let label = if self.error.is_some() {
                        "Try again"
                    } else {
                        "Install"
                    };
                    if primary(ui, label, self.folder.is_ok()).clicked() {
                        if let Err(error) = self.start(ui.ctx()) {
                            self.error = Some(format!("{error:#}"));
                        }
                    }
                    if ui.button("Cancel").clicked() {
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            });
        }

        fn show(&mut self, ctx: &egui::Context) {
            self.poll(ctx);
            egui::TopBottomPanel::bottom("setup-actions")
                .min_height(64.0)
                .resizable(false)
                .frame(
                    Frame::new()
                        .fill(SHEET)
                        .stroke(Stroke::new(1.0_f32, LINE))
                        .inner_margin(egui::Margin::symmetric(26, 12)),
                )
                .show(ctx, |ui| self.footer(ui));
            egui::CentralPanel::default()
                .frame(
                    Frame::new()
                        .fill(CANVAS)
                        .inner_margin(egui::Margin::symmetric(26, 24)),
                )
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| self.body(ui));
                });
        }
    }

    fn primary(ui: &mut Ui, text: &str, enabled: bool) -> egui::Response {
        ui.scope(|ui| {
            let widgets = &mut ui.visuals_mut().widgets;
            widgets.inactive.weak_bg_fill = if enabled { BLUE } else { DISABLED };
            widgets.hovered.weak_bg_fill = BLUE_HOVER;
            widgets.active.weak_bg_fill = BLUE_ACTIVE;
            let text = RichText::new(text).size(14.0).strong().color(if enabled {
                Color32::WHITE
            } else {
                MUTED
            });
            let response = ui.add_enabled(
                enabled,
                Button::new(text)
                    .min_size(vec2(126.0, 38.0))
                    .stroke(Stroke::NONE)
                    .corner_radius(6),
            );
            if response.has_focus() {
                ui.painter().rect_stroke(
                    response.rect.expand(2.0),
                    7,
                    Stroke::new(1.0_f32, BLUE),
                    egui::StrokeKind::Inside,
                );
            }
            response
        })
        .inner
    }

    impl eframe::App for Setup {
        fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
            self.show(ctx);
        }
    }

    pub(super) fn run() -> eframe::Result {
        let logo = icon();
        let options = eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_inner_size(SIZE)
                .with_min_inner_size(SIZE)
                .with_resizable(false)
                .with_icon(logo.clone()),
            ..Default::default()
        };
        eframe::run_native(
            "The Clerk Setup",
            options,
            Box::new(move |cc| {
                configure(&cc.egui_ctx);
                Ok(Box::new(Setup::new(
                    &cc.egui_ctx,
                    current_install_folder(),
                    &logo,
                )))
            }),
        )
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn frame(setup: &mut Setup, ctx: &egui::Context) -> egui::FullOutput {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::Vec2::from(SIZE),
                    )),
                    ..Default::default()
                },
                |ctx| setup.show(ctx),
            )
        }

        fn visible(output: &egui::FullOutput, expected: &str) -> bool {
            output.shapes.iter().any(|shape| match &shape.shape {
                egui::Shape::Text(text) => {
                    text.galley.text().contains(expected)
                        && shape.clip_rect.intersects(text.visual_bounding_rect())
                }
                _ => false,
            })
        }

        #[test]
        fn setup_starts_light_with_opt_in_shortcut_and_no_installation() {
            let ctx = egui::Context::default();
            configure(&ctx);
            let mut setup = Setup::new(
                &ctx,
                Ok(PathBuf::from(
                    r"C:\Users\Example\AppData\Local\Programs\The Clerk",
                )),
                &icon(),
            );
            let output = frame(&mut setup, &ctx);
            assert!(visible(&output, "Set up The Clerk"));
            assert!(visible(&output, "Install folder"));
            assert!(visible(&output, "Add a Start menu shortcut"));
            assert!(!setup.start_menu);
            assert!(setup.completed.is_none() && setup.worker.is_none());
        }

        #[test]
        fn installer_waits_for_receipt_before_showing_completion() {
            let ctx = egui::Context::default();
            configure(&ctx);
            let mut setup = Setup::new(&ctx, Ok("Install folder".into()), &icon());
            let (sender, receiver) = mpsc::channel();
            setup.worker = Some(receiver);
            assert!(visible(
                &frame(&mut setup, &ctx),
                "Installing for this account"
            ));
            assert!(setup.completed.is_none());
            sender
                .send(Ok(Installed {
                    folder: "Verified install folder".into(),
                    executable: "the-clerk-gui.exe".into(),
                    start_menu: true,
                    warnings: vec![],
                }))
                .unwrap();
            let output = frame(&mut setup, &ctx);
            assert!(visible(&output, "The Clerk is ready"));
            assert!(visible(&output, "Verified install folder"));
            assert!(visible(&output, "Start menu shortcut added."));
            assert!(visible(&output, "Open The Clerk"));
        }
    }
}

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
        sync::{
            mpsc::{self, Receiver, TryRecvError},
            OnceLock,
        },
    };

    use anyhow::{Context, Result};
    use eframe::egui::{
        self, vec2, Align, Button, Color32, Frame, Image, Label, Layout, Rect, RichText, Sense,
        Stroke, StrokeKind, Ui, UiBuilder,
    };
    use rfd::FileDialog;

    use the_clerk::ui_theme::{
        self, CHARCOAL as INK, DISABLED, ERROR, ERROR_FILL, FOREST, FOREST_ACTIVE, FOREST_HOVER,
        HOVER, IVORY as CANVAS, LINE, MUTED, SAGE, SURFACE as SHEET, WARNING, WARNING_FILL,
    };

    const SIZE: [f32; 2] = [680.0, 480.0];
    const MIN_SIZE: [f32; 2] = [540.0, 398.0];

    const LOGO: &[u8] = include_bytes!("../../assets/the-clerk.png");
    const LANDSCAPE: &[u8] = include_bytes!("../../assets/home-landscape.png");
    const BUNDLED_OCR: bool = option_env!("CLERK_SETUP_TOOLS_SHA256").is_some();

    struct Installed {
        folder: PathBuf,
        executable: PathBuf,
        start_menu: bool,
        warnings: Vec<String>,
    }

    struct Location {
        parent: PathBuf,
        target: PathBuf,
    }

    struct Setup {
        logo: egui::TextureHandle,
        landscape: egui::TextureHandle,
        folder: Result<PathBuf>,
        custom: Option<Location>,
        location_error: Option<String>,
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
    fn custom_install_folder(parent: &Path) -> Result<PathBuf> {
        the_clerk::windows_setup::custom_install_dir(parent)
    }

    #[cfg(not(windows))]
    fn custom_install_folder(_parent: &Path) -> Result<PathBuf> {
        anyhow::bail!("This installer runs on Windows.")
    }

    #[cfg(windows)]
    fn perform_install(start_menu: bool, parent: Option<&Path>) -> Result<Installed> {
        // The engine validates embedded files or falls back to the legacy
        // companion layout. Do not require a payload folder in the launcher.
        // Never launch as part of install. The completion button is a separate
        // choice, and uses only the executable returned by the backend.
        let options = the_clerk::windows_setup::SetupOptions {
            start_menu_shortcut: start_menu,
            launch: false,
        };
        let report = match parent {
            Some(parent) => the_clerk::windows_setup::install_at(&options, parent),
            None => the_clerk::windows_setup::install(&options),
        }?;
        Ok(Installed {
            folder: report.install_dir,
            executable: report.gui_path,
            start_menu: report.shortcut_created,
            warnings: report.warnings,
        })
    }

    #[cfg(not(windows))]
    fn perform_install(_start_menu: bool, _parent: Option<&Path>) -> Result<Installed> {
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
        ui_theme::install(ctx);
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

    fn landscape(ctx: &egui::Context) -> egui::TextureHandle {
        static ART: OnceLock<egui::ColorImage> = OnceLock::new();
        ctx.load_texture(
            "The Clerk's local landscape",
            ART.get_or_init(|| {
                let image = image::load_from_memory_with_format(LANDSCAPE, image::ImageFormat::Png)
                    .expect("bundled Clerk landscape is a PNG")
                    .into_rgba8();
                egui::ColorImage::from_rgba_unmultiplied(
                    [image.width() as usize, image.height() as usize],
                    image.as_raw(),
                )
            })
            .clone(),
            egui::TextureOptions::LINEAR,
        )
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
                landscape: landscape(ctx),
                folder,
                custom: None,
                location_error: None,
                start_menu: false,
                completed: None,
                worker: None,
                error: None,
            }
        }

        fn start(&mut self, ctx: &egui::Context) -> Result<()> {
            if self.destination().is_err() || self.worker.is_some() || self.completed.is_some() {
                return Ok(());
            }
            let (sender, receiver) = mpsc::channel();
            let wake = ctx.clone();
            let start_menu = self.start_menu;
            let parent = self.custom.as_ref().map(|location| location.parent.clone());
            std::thread::Builder::new()
                .name("clerk-install".into())
                .spawn(move || {
                    let _ = sender.send(perform_install(start_menu, parent.as_deref()));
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

        fn destination(&self) -> Result<&Path, &anyhow::Error> {
            if let Some(location) = &self.custom {
                Ok(&location.target)
            } else {
                self.folder.as_deref()
            }
        }

        fn pick_location(&mut self) {
            if self.worker.is_some() || self.completed.is_some() {
                return;
            }
            let mut dialog = FileDialog::new().set_title("Choose a parent folder for The Clerk");
            if let Ok(current) = self.destination() {
                if let Some(parent) = current.ancestors().skip(1).find(|path| path.is_dir()) {
                    dialog = dialog.set_directory(parent);
                }
            }
            let Some(parent) = dialog.pick_folder() else {
                return;
            };
            match custom_install_folder(&parent) {
                Ok(target) => {
                    self.custom = Some(Location { parent, target });
                    self.location_error = None;
                    self.error = None;
                }
                Err(error) => self.location_error = Some(format!("{error:#}")),
            }
        }

        fn banner(&self, ui: &mut Ui) {
            let (rect, _) =
                ui.allocate_exact_size(vec2(ui.available_width(), 123.0), Sense::hover());
            let paint = ui.painter_at(rect);
            paint.rect_filled(rect, 12, CANVAS);
            let art_width = (rect.height() * self.landscape.aspect_ratio()).min(rect.width());
            let art = Rect::from_min_size(
                rect.right_top() - vec2(art_width, 0.0),
                vec2(art_width, rect.height()),
            );
            Image::new((self.landscape.id(), art.size()))
                .corner_radius(12)
                .paint_at(ui, art);
            let mut fade = egui::Mesh::default();
            let left = rect.left() + rect.width() * 0.54;
            let right = rect.left() + rect.width() * 0.84;
            fade.colored_vertex(egui::pos2(left, rect.top()), CANVAS);
            fade.colored_vertex(egui::pos2(right, rect.top()), Color32::TRANSPARENT);
            fade.colored_vertex(egui::pos2(right, rect.bottom()), Color32::TRANSPARENT);
            fade.colored_vertex(egui::pos2(left, rect.bottom()), CANVAS);
            fade.add_triangle(0, 1, 2);
            fade.add_triangle(0, 2, 3);
            // Extend the ivory wash to the left edge; art begins at the right.
            paint.rect_filled(
                Rect::from_min_max(rect.min, egui::pos2(left, rect.bottom())),
                0,
                CANVAS,
            );
            paint.add(egui::Shape::mesh(fade));
            ui.scope_builder(
                UiBuilder::new().max_rect(rect.shrink2(vec2(12.0, 12.0))),
                |ui| {
                    ui.horizontal(|ui| {
                        ui.add(
                            Image::new((self.logo.id(), vec2(49.0, 49.0))).alt_text("The Clerk"),
                        );
                        ui.label(
                            RichText::new(if self.completed.is_some() {
                                "INSTALLED"
                            } else {
                                "WINDOWS SETUP"
                            })
                            .size(12.0)
                            .strong()
                            .color(FOREST),
                        );
                    });
                    ui.add_space(1.0);
                    let (title, subtitle) = if self.completed.is_some() {
                        ("The Clerk is ready", "Installed for this Windows account.")
                    } else {
                        (
                            "Set up The Clerk",
                            "Your local workspace for PDFs and images.",
                        )
                    };
                    ui.label(
                        RichText::new(title)
                            .font(the_clerk::ui_font::editorial(33.0))
                            .color(FOREST),
                    );
                    ui.label(RichText::new(subtitle).size(13.0).color(MUTED));
                },
            );
        }

        fn location_text(ui: &mut Ui, path: &Path) {
            Frame::new()
                .fill(HOVER)
                .corner_radius(7)
                .inner_margin(9)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.add(
                        Label::new(
                            RichText::new(path.to_string_lossy())
                                .monospace()
                                .size(13.0)
                                .color(INK),
                        )
                        .selectable(true)
                        .wrap(),
                    );
                });
        }

        fn destination_card(&mut self, ui: &mut Ui) {
            card(ui, |ui| {
                let mut change = false;
                let mut reset = false;
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Install folder")
                            .size(16.0)
                            .strong()
                            .color(INK),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if self.completed.is_none() {
                            let enabled = self.worker.is_none();
                            change = ui
                                .add_enabled(enabled, Button::new("Change location…"))
                                .on_hover_text("Choose an existing parent folder for The Clerk")
                                .clicked();
                            if self.custom.is_some() && self.folder.is_ok() {
                                reset = ui
                                    .add_enabled(enabled, Button::new("Use default"))
                                    .clicked();
                            }
                        }
                    });
                });
                if change {
                    self.pick_location();
                }
                if reset {
                    self.custom = None;
                    self.location_error = None;
                    self.error = None;
                }
                ui.add_space(1.0);
                if let Some(done) = &self.completed {
                    Self::location_text(ui, &done.folder);
                    ui.label(
                        RichText::new(if done.start_menu {
                            "Start menu shortcut added."
                        } else {
                            "No Start menu shortcut was added."
                        })
                        .small()
                        .color(MUTED),
                    );
                } else {
                    match self.destination() {
                        Ok(path) => Self::location_text(ui, path),
                        Err(error) => {
                            ui.label(RichText::new(format!("{error:#}")).color(ERROR));
                        }
                    };
                    if let Some(error) = &self.location_error {
                        ui.label(
                            RichText::new(format!("Location unchanged: {error}"))
                                .small()
                                .color(ERROR),
                        );
                    }
                    ui.label(
                        RichText::new(if self.custom.is_some() {
                            "Setup adds a The Clerk subfolder inside the folder you choose."
                        } else {
                            "Installs for this Windows account only. No administrator access needed."
                        })
                        .small()
                        .color(MUTED),
                    );
                }
            });
        }

        fn body(&mut self, ui: &mut Ui) {
            self.banner(ui);
            ui.add_space(8.0);
            self.destination_card(ui);
            ui.add_space(7.0);
            if let Some(done) = &self.completed {
                for warning in &done.warnings {
                    notice(ui, "Check this detail", warning, WARNING, WARNING_FILL);
                }
            } else {
                card(ui, |ui| {
                    ui.add_enabled(
                        self.worker.is_none() && self.destination().is_ok(),
                        egui::Checkbox::new(&mut self.start_menu, "Add a Start menu shortcut"),
                    );
                    ui.label(
                        RichText::new(
                            "Optional. You can also open The Clerk from its install folder.",
                        )
                        .small()
                        .color(MUTED),
                    );
                });
            }
            if let Some(error) = &self.error {
                ui.add_space(6.0);
                let title = if self.completed.is_some() {
                    "Could not open The Clerk"
                } else {
                    "Could not complete setup"
                };
                notice(ui, title, error, ERROR, ERROR_FILL);
            }
            ui.add_space(8.0);
            reassurance(ui);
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
                        "Install The Clerk"
                    };
                    if primary(ui, label, self.destination().is_ok()).clicked() {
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
                .min_height(60.0)
                .resizable(false)
                .frame(
                    Frame::new()
                        .fill(SHEET)
                        .stroke(Stroke::new(1.0_f32, LINE))
                        .inner_margin(egui::Margin::symmetric(22, 10)),
                )
                .show(ctx, |ui| self.footer(ui));
            egui::CentralPanel::default()
                .frame(
                    Frame::new()
                        .fill(CANVAS)
                        .inner_margin(egui::Margin::symmetric(20, 10)),
                )
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| self.body(ui));
                });
        }
    }

    fn card(ui: &mut Ui, content: impl FnOnce(&mut Ui)) {
        Frame::new()
            .fill(SHEET)
            .stroke(Stroke::new(1.0_f32, LINE))
            .corner_radius(12)
            .inner_margin(12)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                content(ui);
            });
    }

    fn notice(ui: &mut Ui, title: &str, text: &str, ink: Color32, fill: Color32) {
        Frame::new()
            .fill(fill)
            .corner_radius(8)
            .inner_margin(10)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(title).strong().color(ink));
                ui.add(
                    Label::new(RichText::new(text).small().color(ink))
                        .selectable(true)
                        .wrap(),
                );
            });
    }

    fn reassurance(ui: &mut Ui) {
        ui.columns(2, |columns| {
            feature(
                &mut columns[0],
                "Local by design",
                "Files stay on this computer.",
                false,
            );
            if BUNDLED_OCR {
                feature(
                    &mut columns[1],
                    "Offline OCR included",
                    "Make scanned PDFs searchable.",
                    true,
                );
            } else {
                feature(
                    &mut columns[1],
                    "No Clerk account",
                    "Open files and get straight to work.",
                    true,
                );
            }
        });
    }

    fn feature(ui: &mut Ui, title: &str, description: &str, scanner: bool) {
        ui.horizontal_top(|ui| {
            let (badge, _) = ui.allocate_exact_size(vec2(30.0, 30.0), Sense::hover());
            let paint = ui.painter();
            paint.rect_filled(badge, 8, SAGE);
            let edge = Stroke::new(1.5_f32, FOREST);
            let center = badge.center();
            if scanner {
                let corners = [[-1.0, -1.0], [1.0, -1.0], [-1.0, 1.0], [1.0, 1.0]];
                for [x, y] in corners {
                    let a = center + vec2(7.5 * x, 7.5 * y);
                    paint.line_segment([a, a - vec2(4.0 * x, 0.0)], edge);
                    paint.line_segment([a, a - vec2(0.0, 4.0 * y)], edge);
                }
                paint.line_segment([center - vec2(4.0, 0.0), center + vec2(4.0, 0.0)], edge);
            } else {
                paint.rect_stroke(
                    Rect::from_center_size(center - vec2(0.0, 1.5), vec2(15.0, 10.0)),
                    2,
                    edge,
                    StrokeKind::Inside,
                );
                let base = center + vec2(0.0, 6.5);
                paint.line_segment([base - vec2(8.0, 0.0), base + vec2(8.0, 0.0)], edge);
            }
            ui.vertical(|ui| {
                ui.label(RichText::new(title).size(13.0).strong().color(INK));
                ui.label(RichText::new(description).size(12.0).color(MUTED));
            });
        });
    }

    fn primary(ui: &mut Ui, text: &str, enabled: bool) -> egui::Response {
        ui.scope(|ui| {
            let widgets = &mut ui.visuals_mut().widgets;
            widgets.inactive.weak_bg_fill = if enabled { FOREST } else { DISABLED };
            widgets.hovered.weak_bg_fill = FOREST_HOVER;
            widgets.active.weak_bg_fill = FOREST_ACTIVE;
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
                    Stroke::new(1.0_f32, FOREST),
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
                .with_min_inner_size(MIN_SIZE)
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
            frame_at(setup, ctx, SIZE)
        }

        fn frame_at(setup: &mut Setup, ctx: &egui::Context, size: [f32; 2]) -> egui::FullOutput {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::Vec2::from(size),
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
            assert!(visible(&output, "Change location…"));
            assert!(visible(&output, "Install The Clerk"));
            assert!(visible(&output, "Local by design"));
            assert!(visible(
                &output,
                if BUNDLED_OCR {
                    "Offline OCR included"
                } else {
                    "No Clerk account"
                }
            ));
            assert!(!setup.start_menu);
            assert!(setup.completed.is_none() && setup.worker.is_none());
        }

        #[test]
        fn compact_layout_keeps_location_and_install_choices_visible() {
            let ctx = egui::Context::default();
            configure(&ctx);
            let mut setup = Setup::new(
                &ctx,
                Ok(PathBuf::from(
                    r"C:\Users\Example\AppData\Local\Programs\The Clerk",
                )),
                &icon(),
            );
            let output = frame_at(&mut setup, &ctx, MIN_SIZE);
            for label in [
                "Set up The Clerk",
                "Change location…",
                "Add a Start menu shortcut",
                "Install The Clerk",
                "Cancel",
            ] {
                assert!(visible(&output, label), "{label} clipped");
            }
        }

        #[test]
        fn failed_install_preserves_the_custom_destination_and_retry() {
            let ctx = egui::Context::default();
            configure(&ctx);
            let mut setup = Setup::new(&ctx, Ok("Default folder".into()), &icon());
            let target = PathBuf::from(r"D:\Local Apps\The Clerk");
            setup.custom = Some(Location {
                parent: r"D:\Local Apps".into(),
                target: target.clone(),
            });
            let (sender, receiver) = mpsc::channel();
            setup.worker = Some(receiver);
            let working = frame(&mut setup, &ctx);
            assert!(visible(&working, "Installing for this account"));
            assert!(!visible(&working, "Install The Clerk"));
            sender
                .send(Err(anyhow::anyhow!("Folder is not writable.")))
                .unwrap();
            let failed = frame(&mut setup, &ctx);
            assert!(visible(&failed, "Could not complete setup"));
            assert!(visible(&failed, "Folder is not writable."));
            assert!(visible(&failed, "Try again"));
            assert!(visible(&failed, "Use default"));
            assert_eq!(setup.destination().unwrap(), target);
            assert!(setup.completed.is_none());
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

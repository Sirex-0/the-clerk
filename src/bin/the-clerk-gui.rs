#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

//! Native, local-first interface. Each job uses the exact same argument parser
//! and file handling as the CLI; the GUI never shells out to another Clerk.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use eframe::egui::{
    self, vec2, Align, Button, Color32, Frame, Label, Layout, RichText, ScrollArea, Stroke,
    TextEdit, Ui,
};
use rfd::FileDialog;

const INK: Color32 = Color32::from_rgb(28, 43, 49);
const MUTED: Color32 = Color32::from_rgb(83, 104, 111);
const ACCENT: Color32 = Color32::from_rgb(0, 104, 87);
const MINT: Color32 = Color32::from_rgb(204, 246, 224);
const CANVAS: Color32 = Color32::from_rgb(244, 247, 246);
const LINE: Color32 = Color32::from_rgb(212, 222, 218);
const ERROR: Color32 = Color32::from_rgb(160, 41, 30);
// The letterform in assets/the-clerk.svg, sampled from the same cubic curves
// for the sidebar and the native window icon. The lower terminal opens a
// little wider, and the rounded stroke stays readable at small icon sizes.
fn clerk_letter() -> Vec<egui::Pos2> {
    let mut points = vec![egui::pos2(45.0, 21.0)];
    for [b, c, d] in [
        [(41.5, 17.7), (37.0, 16.0), (32.0, 16.0)],
        [(22.5, 16.0), (15.5, 22.9), (15.5, 32.0)],
        [(15.5, 41.1), (22.5, 48.0), (32.0, 48.0)],
        [(37.0, 48.0), (41.0, 46.3), (44.0, 43.0)],
    ] {
        let a = *points.last().unwrap();
        let (b, c, d) = (
            egui::vec2(b.0, b.1),
            egui::vec2(c.0, c.1),
            egui::vec2(d.0, d.1),
        );
        for i in 1..=12 {
            let t = i as f32 / 12.0;
            let u = 1.0 - t;
            let sample = a.to_vec2() * u.powi(3)
                + b * (3.0 * u * u * t)
                + c * (3.0 * u * t * t)
                + d * t.powi(3);
            points.push(sample.to_pos2());
        }
    }
    points
}

// Supersampled native window raster, with no SVG runtime dependency.
fn clerk_icon() -> egui::IconData {
    const SIZE: u32 = 64;
    let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    let points = clerk_letter();
    let path: Vec<_> = points
        .windows(2)
        .map(|pair| {
            let a = pair[0];
            let delta = pair[1] - a;
            (a, delta, delta.length_sq().recip())
        })
        .collect();
    for y in 0..SIZE {
        for x in 0..SIZE {
            let mut rgb = [0u32; 3];
            let mut count = 0;
            for j in 0..4 {
                for i in 0..4 {
                    let px = x as f32 + (i as f32 + 0.5) * 0.25;
                    let py = y as f32 + (j as f32 + 0.5) * 0.25;
                    if (px - px.clamp(15.0, 49.0)).powi(2) + (py - py.clamp(15.0, 49.0)).powi(2)
                        > 225.0
                    {
                        continue;
                    }
                    let p = egui::pos2(px, py);
                    let color = if path.iter().any(|&(a, delta, inv)| {
                        let rel = p - a;
                        let t = (rel.dot(delta) * inv).clamp(0.0, 1.0);
                        (rel - t * delta).length_sq() <= 16.0
                    }) {
                        Color32::WHITE
                    } else {
                        ACCENT
                    };
                    for (sum, channel) in rgb.iter_mut().zip(color.to_array()) {
                        *sum += u32::from(channel);
                    }
                    count += 1;
                }
            }
            rgba.extend(rgb.map(|value| (value / count.max(1)) as u8));
            rgba.push(((count * 255 + 8) / 16) as u8);
        }
    }
    egui::IconData {
        rgba,
        width: SIZE,
        height: SIZE,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tool {
    Optimize,
    Merge,
    Select,
    Rotate,
    Jpg,
    Word,
    Slides,
    Excel,
    Html,
    FromJpg,
    FromOffice,
    FromHtml,
}

const GROUPS: &[(&str, &[Tool])] = &[
    (
        "PDF TOOLS",
        &[Tool::Optimize, Tool::Merge, Tool::Select, Tool::Rotate],
    ),
    (
        "EXPORT PDF",
        &[Tool::Jpg, Tool::Word, Tool::Slides, Tool::Excel, Tool::Html],
    ),
    (
        "CREATE PDF",
        &[Tool::FromJpg, Tool::FromOffice, Tool::FromHtml],
    ),
];

impl Tool {
    /// Name, CLI verb, guidance for the selected tool.
    fn details(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Optimize => ("Optimize PDF", "optimize", "Keep the original image quality. Already compressed files may not get smaller."),
            Self::Merge => ("Merge PDFs", "merge", "Combine two or more PDFs in the order shown below."),
            Self::Select => ("Organize pages", "select-pages", "Extract or reorder pages. Omit any pages you want to remove from the new copy."),
            Self::Rotate => ("Rotate pages", "rotate", "Choose a clockwise rotation for the entire PDF or just selected pages."),
            Self::Jpg => ("PDF to JPG", "pdf-to-jpg", "Save one JPG per page using Poppler. Higher resolutions produce larger images."),
            Self::Word => ("PDF to Word", "pdf-to-docx", "Export editable text to DOCX with Poppler (pdftotext). No images, original layout or OCR."),
            Self::Slides => ("PDF to PowerPoint", "pdf-to-pptx", "Create one image per slide with Poppler (pdftoppm). Slide text will not be editable."),
            Self::Excel => ("PDF to Excel", "pdf-to-xlsx", "Estimate text columns with Poppler (pdftotext), one sheet per page. Check results before use. No OCR."),
            Self::Html => ("PDF to HTML", "pdf-to-html", "Export searchable text with page breaks via Poppler (pdftotext). No images or OCR."),
            Self::FromJpg => ("JPG to PDF", "jpg-to-pdf", "Each image becomes a page in the order shown. Original photo metadata is kept."),
            Self::FromOffice => ("Office to PDF", "office-to-pdf", "DOCX and PPTX use local LibreOffice. XLSX exports cell values as text and may include hidden rows and columns."),
            Self::FromHtml => ("HTML to PDF", "html-to-pdf", "Import UTF-8 text, headings and lists. Western European text only. No CSS, scripts or images."),
        }
    }

    fn input(self) -> (&'static str, &'static [&'static str]) {
        match self {
            Self::FromJpg => ("JPEG images", &["jpg", "jpeg"]),
            Self::FromOffice => ("Office document", &["docx", "pptx", "xlsx"]),
            Self::FromHtml => ("HTML file", &["html", "htm"]),
            Self::Merge => ("PDF files", &["pdf"]),
            _ => ("PDF file", &["pdf"]),
        }
    }

    fn accepts(self, path: &Path) -> bool {
        path.extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                self.input()
                    .1
                    .iter()
                    .any(|valid| ext.eq_ignore_ascii_case(valid))
            })
    }

    fn multiple(self) -> bool {
        matches!(self, Self::Merge | Self::FromJpg)
    }

    fn output_type(self) -> &'static str {
        match self {
            Self::Jpg => "folder",
            Self::Word => "docx",
            Self::Slides => "pptx",
            Self::Excel => "xlsx",
            Self::Html => "html",
            _ => "pdf",
        }
    }

    fn suggest(self, first: &Path) -> PathBuf {
        let stem = first.file_stem().unwrap_or_default().to_string_lossy();
        let suffix = match self {
            Self::Optimize => "-optimized",
            Self::Merge => "-merged",
            Self::Select => "-selected",
            Self::Rotate => "-rotated",
            Self::Jpg => return first.with_file_name(format!("{stem}-pages")),
            _ => "",
        };
        first.with_file_name(format!("{stem}{suffix}.{}", self.output_type()))
    }
}

struct Job {
    tool: Tool,
    inputs: Vec<String>,
    output: String,
    pages: String,
    degrees: u16,
    dpi: u32,
}

impl Default for Job {
    fn default() -> Self {
        Self {
            tool: Tool::Optimize,
            inputs: Vec::new(),
            output: String::new(),
            pages: String::new(),
            degrees: 90,
            dpi: 150,
        }
    }
}

impl Job {
    fn refresh_output(&mut self) {
        self.output = self.inputs.first().map_or_else(String::new, |first| {
            self.tool
                .suggest(Path::new(first))
                .to_string_lossy()
                .into_owned()
        });
    }

    fn switch(&mut self, tool: Tool) {
        self.tool = tool;
        self.inputs.retain(|input| tool.accepts(Path::new(input)));
        if !tool.multiple() {
            self.inputs.truncate(1);
        }
        self.pages.clear();
        self.refresh_output();
    }

    fn add(&mut self, files: Vec<PathBuf>) -> Result<()> {
        ensure!(!files.is_empty(), "Choose a local file.");
        ensure!(
            self.tool.multiple() || files.len() == 1,
            "Choose one file at a time for this tool."
        );
        // Validate the whole drop before changing the current selection.
        let mut selected = Vec::with_capacity(files.len());
        for file in files {
            ensure!(
                self.tool.accepts(&file),
                "Choose {} for this tool ({}).",
                self.tool.input().0,
                self.tool.input().1.join(", ")
            );
            selected.push(file.into_os_string().into_string().map_err(|_| {
                anyhow::anyhow!("Rename the file so its path contains only valid Unicode.")
            })?);
        }
        let preserve_destination = self.inputs.is_empty() && !self.output.is_empty();
        if !self.tool.multiple() {
            self.inputs.clear();
            self.pages.clear();
        }
        let fresh = self.inputs.is_empty();
        self.inputs.append(&mut selected);
        if fresh && !preserve_destination {
            self.refresh_output();
        }
        Ok(())
    }

    fn args(&self) -> Result<Vec<String>> {
        ensure!(!self.inputs.is_empty(), "Choose an input file.");
        ensure!(
            self.tool != Tool::Merge || self.inputs.len() >= 2,
            "Choose at least two PDFs to merge."
        );
        ensure!(!self.output.trim().is_empty(), "Choose a destination.");
        if self.tool != Tool::Jpg {
            let ext = self.tool.output_type();
            ensure!(
                Path::new(&self.output)
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case(ext)),
                "Choose a filename ending in .{ext}."
            );
        }
        let mut args = vec![self.tool.details().1.to_owned()];
        if self.tool.multiple() {
            args.push(self.output.clone());
            args.extend_from_slice(&self.inputs);
            return Ok(args);
        }
        args.push(self.inputs[0].clone());
        args.push(self.output.clone());
        match self.tool {
            Tool::Jpg => args.push(self.dpi.to_string()),
            Tool::Rotate => {
                args.push(self.degrees.to_string());
                if !self.pages.trim().is_empty() {
                    args.push(self.pages.clone());
                }
            }
            Tool::Select => {
                ensure!(
                    !self.pages.trim().is_empty(),
                    "List the pages to keep, for example 3,1,2."
                );
                args.push(self.pages.clone());
            }
            _ => {}
        }
        Ok(args)
    }
}

#[derive(Default)]
struct Clerk {
    job: Job,
    worker: Option<Receiver<Result<()>>>,
    status: Option<Result<()>>,
    close_when_done: bool,
}

impl Clerk {
    fn add_files(&mut self, files: Vec<PathBuf>) {
        self.status = self.job.add(files).err().map(Err);
    }

    fn browse(&mut self) {
        let (name, exts) = self.job.tool.input();
        let dialog = FileDialog::new().add_filter(name, exts);
        if self.job.tool.multiple() {
            if let Some(files) = dialog.pick_files() {
                self.add_files(files);
            }
        } else if let Some(file) = dialog.pick_file() {
            self.add_files(vec![file]);
        }
    }

    fn save_as(&mut self) {
        let output = Path::new(&self.job.output);
        let mut dialog = FileDialog::new();
        if let Some(parent) = output.parent() {
            dialog = dialog.set_directory(parent);
        }
        let selected = if self.job.tool == Tool::Jpg {
            dialog.pick_folder()
        } else {
            let ext = self.job.tool.output_type();
            if let Some(name) = output.file_name() {
                dialog = dialog.set_file_name(name.to_string_lossy());
            }
            dialog
                .add_filter(ext.to_uppercase(), &[ext])
                .save_file()
                .map(|path| {
                    if path.extension().is_none() {
                        path.with_extension(ext)
                    } else {
                        path
                    }
                })
        };
        if let Some(path) = selected {
            match path.into_os_string().into_string() {
                Ok(output) => {
                    self.job.output = output;
                    self.status = None;
                }
                Err(_) => {
                    self.status = Some(Err(anyhow::anyhow!("Choose a path with valid Unicode.")))
                }
            }
        }
    }

    fn start(&mut self, ctx: &egui::Context) -> Result<()> {
        let args = self.job.args()?;
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        std::thread::Builder::new()
            .name("clerk-job".into())
            .spawn(move || {
                let _ = tx.send(the_clerk::run(&args));
                wake.request_repaint();
            })
            .context("Could not start the file operation")?;
        self.worker = Some(rx);
        Ok(())
    }

    fn poll(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.worker else { return };
        match rx.try_recv() {
            Ok(result) => self.status = Some(result),
            Err(TryRecvError::Disconnected) => {
                self.status = Some(Err(anyhow::anyhow!("The file operation stopped unexpectedly. Inspect the destination before retrying.")));
            }
            Err(TryRecvError::Empty) => {
                if ctx.input(|i| i.viewport().close_requested()) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                    self.close_when_done = true;
                }
                ctx.request_repaint_after(Duration::from_millis(250));
                return;
            }
        }
        self.worker = None;
        if self.close_when_done && matches!(self.status, Some(Ok(()))) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        self.close_when_done = false;
    }

    fn navigation(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let (logo, _) = ui.allocate_exact_size(vec2(32.0, 32.0), egui::Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(logo, 7.5, ACCENT);
            let path: Vec<_> = clerk_letter()
                .into_iter()
                .map(|p| logo.min + p.to_vec2() * 0.5)
                .collect();
            if let (Some(&first), Some(&last)) = (path.first(), path.last()) {
                painter.circle_filled(first, 2.0, Color32::WHITE);
                painter.circle_filled(last, 2.0, Color32::WHITE);
            }
            painter.add(egui::Shape::line(
                path,
                Stroke::new(4.0_f32, Color32::WHITE),
            ));
            ui.label(RichText::new("The Clerk").size(23.0).strong().color(INK));
        });
        ui.add_space(12.0);
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.visuals_mut().widgets.inactive.weak_bg_fill = Color32::WHITE;
        ui.visuals_mut().widgets.hovered.weak_bg_fill = CANVAS;
        ui.visuals_mut().widgets.active.weak_bg_fill = MINT;
        for &(heading, tools) in GROUPS {
            ui.add_space(14.0);
            ui.label(RichText::new(heading).size(12.0).strong().color(MUTED));
            ui.add_space(3.0);
            for &tool in tools {
                let active = tool == self.job.tool;
                let ink = if active { ACCENT } else { INK };
                let mut button = Button::new(RichText::new(tool.details().0).size(14.0).color(ink))
                    .min_size(vec2(ui.available_width(), 33.0))
                    .corner_radius(6)
                    .stroke(Stroke::NONE);
                if active {
                    button = button.fill(MINT);
                }
                let response = ui.add(button);
                if response.has_focus() {
                    ui.painter().rect_stroke(
                        response.rect,
                        6,
                        Stroke::new(1.5_f32, ACCENT),
                        egui::StrokeKind::Inside,
                    );
                }
                if response.clicked() && !active {
                    self.job.switch(tool);
                    self.status = None;
                }
            }
        }
    }

    fn input_list(&mut self, ui: &mut Ui) {
        let tool = self.job.tool;
        if self.job.inputs.is_empty() {
            let hovering = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());
            let fill = if hovering {
                MINT
            } else {
                Color32::from_rgb(230, 244, 237)
            };
            Frame::new()
                .fill(fill)
                .corner_radius(10)
                .inner_margin(22)
                .show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        // The tray echoes the folded file mark in the tool rail.
                        let (r, _) = ui.allocate_exact_size(vec2(46.0, 42.0), egui::Sense::hover());
                        let painter = ui.painter();
                        let base = r.min + vec2(11.0, 0.0);
                        let page = egui::Rect::from_min_size(base, vec2(24.0, 30.0));
                        painter.rect(
                            page,
                            3,
                            Color32::WHITE,
                            Stroke::new(1.5_f32, ACCENT),
                            egui::StrokeKind::Inside,
                        );
                        for (y, w) in [(8.0, 12.0), (13.0, 12.0), (18.0, 7.0)] {
                            let a = base + vec2(6.0, y);
                            painter
                                .line_segment([a, a + vec2(w, 0.0)], Stroke::new(1.5_f32, ACCENT));
                        }
                        let tray = [(3.0, 25.0), (3.0, 36.0), (43.0, 36.0), (43.0, 25.0)]
                            .map(|(x, y)| r.min + vec2(x, y));
                        painter.add(egui::Shape::line(
                            tray.to_vec(),
                            Stroke::new(2.0_f32, ACCENT),
                        ));
                        let prompt = if tool.multiple() {
                            format!("Drop {} here", tool.input().0)
                        } else {
                            format!(
                                "Drop a{} {} here",
                                if matches!(tool, Tool::FromOffice | Tool::FromHtml) {
                                    "n"
                                } else {
                                    ""
                                },
                                tool.input().0
                            )
                        };
                        ui.label(RichText::new(prompt).size(18.0).color(INK).strong());
                        ui.add_space(5.0);
                        let label = if tool.multiple() {
                            "Choose files"
                        } else {
                            "Choose file"
                        };
                        if primary(ui, label, true)
                            .on_hover_text(open_shortcut())
                            .clicked()
                        {
                            self.browse();
                        }
                    });
                });
            return;
        }

        let count = self.job.inputs.len();
        let mut remove = None;
        let mut swap = None;
        ScrollArea::vertical()
            .id_salt("inputs")
            .max_height(180.0)
            .show(ui, |ui| {
                for (index, file) in self.job.inputs.iter().enumerate() {
                    ui.horizontal(|ui| {
                        if tool.multiple() {
                            ui.label(
                                RichText::new(format!("{:02}", index + 1))
                                    .color(MUTED)
                                    .monospace(),
                            );
                        }
                        let name = Path::new(file)
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy();
                        let controls = if count > 1 { 202.0 } else { 88.0 };
                        let name_width = (ui.available_width() - controls).max(60.0);
                        ui.allocate_ui_with_layout(
                            vec2(name_width, 30.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.add(Label::new(RichText::new(name).color(INK)).truncate())
                                    .on_hover_text(file);
                            },
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.button("Remove").clicked() {
                                remove = Some(index);
                            }
                            if count > 1 {
                                if ui
                                    .add_enabled(index + 1 < count, Button::new("Down"))
                                    .clicked()
                                {
                                    swap = Some((index, index + 1));
                                }
                                if ui.add_enabled(index > 0, Button::new("Up")).clicked() {
                                    swap = Some((index, index - 1));
                                }
                            }
                        });
                    });
                }
            });
        if let Some(index) = remove {
            self.job.inputs.remove(index);
            if self.job.inputs.is_empty() {
                self.job.output.clear();
                self.job.pages.clear();
            }
            self.status = None;
        } else if let Some((a, b)) = swap {
            self.job.inputs.swap(a, b);
            self.status = None;
        }
    }

    fn options(&mut self, ui: &mut Ui) {
        let job = &mut self.job;
        if job.tool == Tool::Jpg {
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.label("Resolution");
                if ui
                    .add(egui::Slider::new(&mut job.dpi, 36..=600).suffix(" DPI"))
                    .changed()
                {
                    self.status = None;
                }
            });
        }
        if job.tool == Tool::Rotate {
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.label("Clockwise");
                for degrees in [90, 180, 270] {
                    if ui
                        .selectable_value(&mut job.degrees, degrees, format!("{degrees}°"))
                        .changed()
                    {
                        self.status = None;
                    }
                }
            });
        }
        if matches!(job.tool, Tool::Select | Tool::Rotate) {
            ui.add_space(8.0);
            let hint = if job.tool == Tool::Rotate {
                "Leave blank for all pages"
            } else {
                "In the order to keep, e.g. 3,1,2"
            };
            ui.label("Pages");
            if ui
                .add(
                    TextEdit::singleline(&mut job.pages)
                        .hint_text(hint)
                        .desired_width(f32::INFINITY)
                        .margin(8),
                )
                .changed()
            {
                self.status = None;
            }
            ui.label(
                RichText::new("List each page once, starting at 1. Separate numbers with commas.")
                    .small()
                    .color(MUTED),
            );
        }
    }

    fn workspace(&mut self, ui: &mut Ui) {
        let (name, _, help) = self.job.tool.details();
        ui.label(RichText::new(name).size(26.0).strong().color(INK));
        ui.label(RichText::new(help).size(14.0).color(MUTED));
        ui.add_space(17.0);
        Frame::new()
            .fill(Color32::WHITE)
            .stroke(Stroke::new(1.0_f32, LINE))
            .inner_margin(20)
            .corner_radius(12)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let multiple = self.job.tool.multiple();
                    let source = if multiple {
                        format!("Source files ({})", self.job.inputs.len())
                    } else {
                        "Source file".into()
                    };
                    ui.label(RichText::new(source).strong().size(16.0).color(INK));
                    if !self.job.inputs.is_empty() {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let label = if multiple {
                                "Add files"
                            } else {
                                "Replace file"
                            };
                            if ui.button(label).on_hover_text(open_shortcut()).clicked() {
                                self.browse();
                            }
                        });
                    }
                });
                ui.add_space(7.0);
                self.input_list(ui);
                self.options(ui);
                ui.add_space(13.0);
                ui.separator();
                ui.add_space(10.0);
                let folder = self.job.tool == Tool::Jpg;
                let title = if folder { "Output folder" } else { "Save as" };
                ui.label(RichText::new(title).strong().size(16.0));
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let field = TextEdit::singleline(&mut self.job.output)
                        .hint_text("Choose a source file to suggest a path")
                        .desired_width((ui.available_width() - 112.0).max(120.0))
                        .margin(8);
                    if ui.add(field).on_hover_text(&self.job.output).changed() {
                        self.status = None;
                    }
                    if ui.button("Browse…").clicked() {
                        self.save_as();
                    }
                });
                ui.label(
                    RichText::new("Choose a new name. The Clerk never overwrites existing files.")
                        .small()
                        .color(MUTED),
                );
            });
    }

    // Keep the action, any error and its remedy visible even when a long
    // source list or a small window requires scrolling the editor.
    fn actions(&mut self, ui: &mut Ui, run_key: bool) {
        if self.worker.is_some() {
            ui.horizontal_wrapped(|ui| {
                ui.spinner();
                ui.label("Processing on this computer…");
                if self.close_when_done && ui.button("Keep open when finished").clicked() {
                    self.close_when_done = false;
                }
            });
            return;
        }
        if let Some(Err(error)) = &self.status {
            Frame::new()
                .fill(Color32::from_rgb(255, 239, 235))
                .inner_margin(10)
                .corner_radius(6)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ScrollArea::vertical()
                        .id_salt("error")
                        .max_height(80.0)
                        .show(ui, |ui| {
                            ui.colored_label(ERROR, format!("Could not continue: {error:#}"));
                        });
                });
            ui.add_space(4.0);
        }
        let job = &self.job;
        let action = match job.tool {
            Tool::Optimize => "Optimize PDF",
            Tool::Merge => "Merge PDFs",
            Tool::Select | Tool::Rotate => "Save new PDF",
            Tool::FromJpg | Tool::FromOffice | Tool::FromHtml => "Create PDF",
            Tool::Jpg => "Export JPGs",
            Tool::Word => "Export DOCX",
            Tool::Slides => "Export PPTX",
            Tool::Excel => "Export XLSX",
            Tool::Html => "Export HTML",
        };
        let missing = if job.inputs.is_empty() {
            Some("Choose a source file to get started.")
        } else if job.tool == Tool::Merge && job.inputs.len() < 2 {
            Some("Add another PDF to merge.")
        } else if job.tool == Tool::Select && job.pages.trim().is_empty() {
            Some("List the pages to keep.")
        } else if job.output.trim().is_empty() {
            Some("Choose a destination.")
        } else {
            None
        };
        let mut submit = run_key;
        ui.horizontal(|ui| {
            let available = (ui.available_width() - 152.0).max(60.0);
            ui.allocate_ui_with_layout(
                vec2(available, 38.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    if let Some(Ok(())) = self.status {
                        ui.label(RichText::new("Saved").strong().color(ACCENT));
                        if ui.button("Copy path").on_hover_text(&job.output).clicked() {
                            ui.ctx().copy_text(job.output.clone());
                        }
                    } else {
                        ui.add(
                            Label::new(
                                RichText::new(
                                    missing.unwrap_or("Your original files stay on this computer."),
                                )
                                .color(MUTED),
                            )
                            .wrap(),
                        );
                    }
                },
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let shortcut = if cfg!(target_os = "macos") {
                    "Cmd+Enter"
                } else {
                    "Ctrl+Enter"
                };
                submit |= primary(ui, action, missing.is_none())
                    .on_hover_text(shortcut)
                    .clicked();
            });
        });
        if submit {
            self.status = self.start(ui.ctx()).err().map(Err);
        }
    }

    fn show(&mut self, ctx: &egui::Context) {
        self.poll(ctx);
        let idle = self.worker.is_none();
        let mut run_key = false;
        if idle {
            let files = ctx.input(|i| i.raw.dropped_files.clone());
            if !files.is_empty() {
                if let Some(paths) = files
                    .into_iter()
                    .map(|f| f.path)
                    .collect::<Option<Vec<_>>>()
                {
                    self.add_files(paths);
                } else {
                    self.status = Some(Err(anyhow::anyhow!(
                        "Drop local files or use the file picker."
                    )));
                }
            }
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::O)) {
                self.browse();
            }
            run_key = ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter));
        }
        egui::SidePanel::left("tools")
            .exact_width(211.0)
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(Color32::WHITE)
                    .inner_margin(egui::Margin::symmetric(16, 22)),
            )
            .show(ctx, |ui| {
                ScrollArea::vertical().id_salt("navigation").show(ui, |ui| {
                    ui.add_enabled_ui(idle, |ui| self.navigation(ui));
                });
            });
        egui::TopBottomPanel::bottom("actions")
            .min_height(68.0)
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(Color32::WHITE)
                    .inner_margin(egui::Margin::symmetric(28, 14)),
            )
            .show(ctx, |ui| self.actions(ui, run_key));
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(CANVAS)
                    .inner_margin(egui::Margin::symmetric(28, 24)),
            )
            .show(ctx, |ui| {
                ScrollArea::vertical().id_salt("workspace").show(ui, |ui| {
                    ui.add_enabled_ui(self.worker.is_none(), |ui| self.workspace(ui));
                });
            });
    }
}

fn open_shortcut() -> &'static str {
    if cfg!(target_os = "macos") {
        "Cmd+O"
    } else {
        "Ctrl+O"
    }
}

fn primary(ui: &mut Ui, label: &str, enabled: bool) -> egui::Response {
    ui.scope(|ui| {
        let widgets = &mut ui.visuals_mut().widgets;
        widgets.inactive.weak_bg_fill = if enabled {
            ACCENT
        } else {
            Color32::from_rgb(210, 220, 218)
        };
        widgets.hovered.weak_bg_fill = Color32::from_rgb(0, 83, 72);
        widgets.active.weak_bg_fill = Color32::from_rgb(0, 63, 52);
        let color = if enabled { Color32::WHITE } else { INK };
        let label = RichText::new(label).strong().color(color);
        ui.add_enabled_ui(enabled, |ui| {
            ui.add_sized(
                vec2(138.0, 38.0),
                Button::new(label).stroke(Stroke::NONE).corner_radius(6),
            )
        })
        .inner
    })
    .inner
}

impl eframe::App for Clerk {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.show(ctx);
    }
}

fn configure(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Light);
    let mut visuals = egui::Visuals::light();
    visuals.override_text_color = Some(INK);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(126, 144, 145));
    visuals.widgets.inactive.weak_bg_fill = Color32::WHITE;
    visuals.widgets.inactive.corner_radius = 5.into();
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(234, 244, 239);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.5_f32, ACCENT);
    visuals.widgets.hovered.corner_radius = 5.into();
    visuals.widgets.active.bg_stroke = Stroke::new(1.5_f32, ACCENT);
    visuals.widgets.active.corner_radius = 5.into();
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, LINE);
    visuals.selection.bg_fill = MINT;
    visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT);
    visuals.interact_cursor = Some(egui::CursorIcon::PointingHand);
    ctx.set_visuals(visuals);
    ctx.style_mut(|style| {
        style
            .text_styles
            .insert(egui::TextStyle::Small, egui::FontId::proportional(13.0));
        style.spacing.button_padding = vec2(10.0, 6.0);
        style.spacing.item_spacing = vec2(8.0, 6.0);
        style
            .text_styles
            .insert(egui::TextStyle::Body, egui::FontId::proportional(14.0));
        style
            .text_styles
            .insert(egui::TextStyle::Button, egui::FontId::proportional(14.0));
    });
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([900.0, 660.0])
            .with_min_inner_size([720.0, 520.0])
            .with_icon(clerk_icon())
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        "The Clerk",
        options,
        Box::new(|cc| {
            configure(&cc.egui_ctx);
            Ok(Box::<Clerk>::default())
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Modifiers, RawInput};

    #[test]
    fn window_icon_has_transparent_corners_and_an_open_letter_c() {
        let icon = clerk_icon();
        assert_eq!(icon.rgba.len(), 64 * 64 * 4);
        assert_eq!(icon.rgba[3], 0);
        let pixel = |x: usize, y: usize| &icon.rgba[4 * (64 * y + x)..][..4];
        assert_eq!(pixel(15, 32), Color32::WHITE.to_array());
        assert_eq!(pixel(45, 32), ACCENT.to_array());
    }

    #[test]
    fn paths_and_settings_reach_the_cli_without_a_shell() {
        let mut job = Job::default();
        job.add(vec!["April & May.PDF".into()]).unwrap();
        job.switch(Tool::Merge);
        assert!(job.args().is_err());
        assert!(job.add(vec!["file.pdf".into(), "oops.txt".into()]).is_err());
        assert_eq!(job.inputs.len(), 1);
        job.add(vec!["Section 2.pdf".into()]).unwrap();
        assert_eq!(
            job.args().unwrap(),
            [
                "merge",
                "April & May-merged.pdf",
                "April & May.PDF",
                "Section 2.pdf"
            ]
        );
        job.switch(Tool::Rotate);
        assert_eq!(
            job.args().unwrap(),
            ["rotate", "April & May.PDF", "April & May-rotated.pdf", "90"]
        );
        job.pages = "1,3".into();
        assert_eq!(job.args().unwrap().last().unwrap(), "1,3");
        job.switch(Tool::Select);
        assert!(job.args().is_err());
        job.pages = "3,1".into();
        assert_eq!(
            job.args().unwrap(),
            [
                "select-pages",
                "April & May.PDF",
                "April & May-selected.pdf",
                "3,1"
            ]
        );
        job.switch(Tool::Jpg);
        job.dpi = 210;
        assert_eq!(
            job.args().unwrap(),
            ["pdf-to-jpg", "April & May.PDF", "April & May-pages", "210"]
        );
        job.switch(Tool::FromOffice);
        assert!(job.inputs.is_empty());
        assert!(job.output.is_empty());
    }

    fn click(output: &egui::FullOutput, label: &str) -> RawInput {
        let pos = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == label => {
                    Some(text.visual_bounding_rect().center())
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("{label} not visible"));
        let button = |pressed| Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        RawInput {
            events: vec![Event::PointerMoved(pos), button(true), button(false)],
            ..Default::default()
        }
    }

    #[test]
    fn compact_window_keeps_actions_visible_and_reports_invalid_drops() {
        let mut app = Clerk::default();
        app.job.switch(Tool::Rotate);
        let ctx = egui::Context::default();
        configure(&ctx);
        let size = vec2(720.0, 520.0);
        let input = RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            dropped_files: vec![egui::DroppedFile {
                path: Some("not_a_pdf.jpg".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| app.show(ctx));
        let output = ctx.run(RawInput::default(), |ctx| app.show(ctx));
        assert!(matches!(app.status, Some(Err(_))));
        for expected in ["Save new PDF", "Could not continue:"] {
            let rect = output
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Text(text) if text.galley.text().starts_with(expected) => {
                        Some(text.visual_bounding_rect())
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{expected} not found"));
            assert!(
                rect.max.x <= size.x && rect.max.y <= size.y,
                "{expected} clipped: {rect:?}"
            );
        }
    }

    #[test]
    fn desktop_drop_and_click_creates_a_real_pdf() -> Result<()> {
        // Exercise the same layout, input and worker as the native app. No
        // display, portal, external converter, or test fixture files needed.
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("test image.jpg");
        image::RgbImage::new(32, 24).save(&source)?;
        let ctx = egui::Context::default();
        configure(&ctx);
        let mut app = Clerk::default();
        let first = ctx.run(
            RawInput {
                system_theme: Some(egui::Theme::Dark),
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(900.0, 660.0),
                )),
                ..Default::default()
            },
            |ctx| app.show(ctx),
        );
        assert_eq!(ctx.theme(), egui::Theme::Light);
        assert!(!ctx.style().visuals.dark_mode);
        let _ = ctx.run(click(&first, "JPG to PDF"), |ctx| app.show(ctx));
        assert!(app.job.tool == Tool::FromJpg);
        let selected = ctx.run(
            RawInput {
                dropped_files: vec![egui::DroppedFile {
                    path: Some(source.clone()),
                    ..Default::default()
                }],
                ..Default::default()
            },
            |ctx| app.show(ctx),
        );
        let _ = ctx.run(click(&selected, "Create PDF"), |ctx| app.show(ctx));
        let receiver = app.worker.take().context("button did not start a job")?;
        receiver.recv_timeout(Duration::from_secs(15))??;
        let output = source.with_extension("pdf");
        assert_eq!(lopdf::Document::load(&output)?.get_pages().len(), 1);
        assert!(source.is_file());
        Ok(())
    }
}

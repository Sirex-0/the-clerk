//! The document workspace. Existing edit jobs still use the shared CLI
//! parser and safe save-to-copy path; only explicit saves change content.

use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
};

use anyhow::{ensure, Context, Result};
use eframe::egui::{
    self, vec2, Align, Align2, Button, Color32, FontId, Frame, Label, Layout, Rect, RichText,
    Sense, Stroke, StrokeKind, TextEdit, Ui,
};
use sha2::{Digest, Sha256};
use the_clerk::thumbnails;

use super::{Clerk, JobSuccess, Tool, ACCENT, INK, LINE, MUTED, SELECTED};

mod inline_canvas;
mod inline_state;
mod page_rail;
mod tool_search;
#[cfg(windows)]
mod windows_preview;

const CANVAS: Color32 = Color32::from_rgb(235, 239, 245);
const PAPER: Color32 = Color32::from_rgb(255, 255, 255);
const PREVIEW_EDGE: u32 = 384;
const EDIT: &[(Tool, &str)] = &[
    (Tool::Replace, "Find & Replace"),
    (Tool::Watermark, "Watermark"),
    (Tool::Signature, "Typed signature"),
];
const ORGANIZE: &[(Tool, &str)] = &[
    (Tool::Select, "Organize pages"),
    (Tool::Rotate, "Rotate"),
    (Tool::Crop, "Crop"),
    (Tool::Number, "Page numbers"),
    (Tool::Merge, "Merge PDFs"),
];
const OFFICE_EXPORTS: &[(Tool, &str)] = &[
    (Tool::Word, "Word"),
    (Tool::Excel, "Excel"),
    (Tool::Slides, "PowerPoint"),
];
const OTHER_EXPORTS: &[(Tool, &str)] = &[(Tool::Jpg, "JPG"), (Tool::Html, "HTML")];
const DOCUMENT_TOOLS: &[(Tool, &str)] =
    &[(Tool::Optimize, "Optimize PDF"), (Tool::Ocr, "OCR a scan")];
const MULTI_DOCUMENT_TOOLS: &[(Tool, &str)] =
    &[(Tool::Compare, "Compare PDFs"), (Tool::Merge, "Merge PDFs")];
const PROTECT: &[(Tool, &str)] = &[
    (Tool::Protect, "Password protect"),
    (Tool::Unlock, "Unlock"),
    (Tool::Redact, "Redact area"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Edit,
    Organize,
    Convert,
    View,
    Protect,
    Tools,
}

fn tool_tab(tool: Tool) -> Option<Tab> {
    [
        (Tab::Edit, EDIT),
        (Tab::Organize, ORGANIZE),
        (Tab::Convert, OFFICE_EXPORTS),
        (Tab::Convert, OTHER_EXPORTS),
        (Tab::Protect, PROTECT),
        (Tab::Tools, DOCUMENT_TOOLS),
        (Tab::Tools, MULTI_DOCUMENT_TOOLS),
    ]
    .into_iter()
    .find_map(|(tab, tools)| {
        tools
            .iter()
            .any(|&(candidate, _)| candidate == tool)
            .then_some(tab)
    })
}

pub(super) fn supports(tool: Tool) -> bool {
    tool_tab(tool).is_some()
}

type SourceMark = (u64, std::time::SystemTime);
pub(super) type InlineJob = Box<dyn FnOnce() -> Result<JobSuccess> + Send>;

struct RenderedPage {
    page: u32,
    count: u32,
    pixels: image::RgbaImage,
    stamp: Option<SourceMark>,
    digest: Option<[u8; 32]>,
}

struct PendingPage {
    ticket: u64,
    page: u32,
    receiver: Receiver<Result<RenderedPage>>,
}

#[derive(Default)]
pub(super) struct EditWorkspace {
    viewing: bool,
    fit_width: bool,
    find_preview: bool,
    find_focus: bool,
    confirm_find_switch: bool,
    source: Option<PathBuf>,
    preview: Option<PathBuf>,
    saved: bool,
    page: u32,
    count: u32,
    ticket: u64,
    image: Option<egui::TextureHandle>,
    preview_stamp: Option<SourceMark>,
    preview_digest: Option<[u8; 32]>,
    inline: inline_state::State,
    inline_dirty: bool,
    pending: Option<PendingPage>,
    error: Option<String>,
    pages_hidden: bool,
    rail: page_rail::Rail,
    tool_search: tool_search::ToolSearch,
}

impl EditWorkspace {
    pub(super) fn viewing(&self) -> bool {
        self.viewing
    }

    pub(super) fn leave_view(&mut self) {
        self.viewing = false;
    }

    pub(super) fn enter_inline(&mut self) {
        self.viewing = false;
        self.inline.selected = true;
    }

    pub(super) fn leave_inline(&mut self) {
        self.inline.selected = false;
        self.inline.close_field();
    }

    pub(super) fn inline_selected(&self) -> bool {
        self.inline.selected
    }

    pub(super) fn has_pending_inline_edit(&self) -> bool {
        self.inline.has_field() || self.inline.staged_page().is_some()
    }

    pub(super) fn inline_issue(&self) -> Option<&'static str> {
        if self.inline.saving {
            Some("Saving the edited copy…")
        } else if self.inline.has_field() {
            Some("Apply or cancel the in-page draft first.")
        } else if self.inline.staged_page().is_none() {
            Some("Select text on the original page and apply a change.")
        } else {
            None
        }
    }

    pub(super) fn inline_save(&self, source: &Path, output: &Path) -> Result<InlineJob> {
        self.inline.job(source, output)
    }

    pub(super) fn mark_inline_save_started(&mut self) {
        self.inline.saving = true;
    }

    pub(super) fn finish_inline_save(&mut self, success: bool) {
        if !std::mem::take(&mut self.inline.saving) || !success {
            return;
        }
        self.inline.discard();
        self.saved = true;
        self.invalidate(self.page.max(1));
    }

    fn sync_document(&mut self, source: &Path, saved: Option<&Path>) {
        let changed_source = self.source.as_deref() != Some(source);
        if changed_source {
            self.inline.source_changed();
            self.source = Some(source.to_path_buf());
            self.saved = false;
            self.fit_width = false;
            self.page = 1;
        }
        self.saved &= saved.is_some();
        let active = if self.saved {
            saved.unwrap_or(source)
        } else {
            source
        };
        if changed_source || self.preview.as_deref() != Some(active) {
            let current_page = self.page.max(1);
            self.preview = Some(active.to_path_buf());
            self.invalidate(current_page);
        }
    }

    fn invalidate(&mut self, page: u32) {
        self.ticket = self.ticket.wrapping_add(1);
        self.page = page;
        self.count = 0;
        self.image = None;
        self.preview_stamp = None;
        self.preview_digest = None;
        self.inline.close_field();
        self.error = None;
    }

    fn poll(&mut self, ctx: &egui::Context) {
        let Some(pending) = self.pending.as_ref() else {
            return;
        };
        let result = match pending.receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(anyhow::anyhow!("The page renderer stopped.")),
        };
        let current = pending.ticket == self.ticket && pending.page == self.page;
        self.pending = None;
        if !current {
            return;
        }
        match result {
            Ok(frame) => {
                self.page = frame.page;
                self.count = frame.count;
                self.preview_stamp = frame.stamp;
                self.preview_digest = frame.digest;
                let size = [
                    frame.pixels.width() as usize,
                    frame.pixels.height() as usize,
                ];
                let image = egui::ColorImage::from_rgba_unmultiplied(size, frame.pixels.as_raw());
                self.image = Some(ctx.load_texture(
                    "clerk-editor-page",
                    image,
                    egui::TextureOptions::LINEAR,
                ));
            }
            Err(error) => self.error = Some(format!("{error:#}")),
        }
    }

    fn load(&mut self, ctx: &egui::Context) {
        if self.pending.is_some() || self.image.is_some() || self.error.is_some() {
            return;
        }
        let Some(path) = self.preview.clone() else {
            return;
        };
        let ticket = self.ticket;
        let page = self.page.max(1);
        let (sender, receiver) = mpsc::channel();
        let ctx = ctx.clone();
        let fingerprint = self.inline.selected && !self.saved && !self.viewing;
        match std::thread::Builder::new()
            .name("clerk-editor-preview".into())
            .spawn(move || {
                let result = render(&path, page, fingerprint);
                let _ = sender.send(result);
                ctx.request_repaint();
            }) {
            Ok(_) => {
                self.pending = Some(PendingPage {
                    ticket,
                    page,
                    receiver,
                })
            }
            Err(error) => {
                self.error = Some(format!("Could not start the preview renderer: {error}"))
            }
        }
    }

    fn turn_page(&mut self, page: u32) {
        if self.inline.has_field() {
            self.inline.transition_notice =
                Some("Apply or cancel the in-page draft before changing pages.");
            return;
        }
        if self.pending.is_none() && (1..=self.count).contains(&page) && self.page != page {
            self.page = page;
            self.image = None;
            self.error = None;
        }
    }

    fn viewed_source_page(&self) -> Option<u32> {
        (!self.saved && self.image.is_some()).then_some(self.page)
    }

    fn cover_for(&self, source: &Path) -> Option<&egui::TextureHandle> {
        if self.viewed_source_page() == Some(1)
            && self.source.as_deref() == Some(source)
            && self.preview.as_deref() == Some(source)
        {
            self.image.as_ref()
        } else {
            None
        }
    }

    fn document(
        &mut self,
        ui: &mut Ui,
        source: &Path,
        saved: Option<&Path>,
        viewport: f32,
        wide: bool,
    ) {
        self.sync_document(source, saved);
        self.poll(ui.ctx());
        if !wide || self.pages_hidden {
            self.canvas(ui, source, saved, viewport, wide);
            return;
        }
        let total = ui.available_width();
        let pane_height = viewport.clamp(180.0, 850.0);
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                vec2(page_rail::WIDTH, pane_height),
                Layout::top_down(Align::Min),
                |ui| {
                    Frame::new()
                        .fill(PAPER)
                        .inner_margin(egui::Margin::same(5))
                        .corner_radius(8)
                        .show(ui, |ui| {
                            let clicked = self.rail.show(
                                ui,
                                page_rail::Document {
                                    path: self.preview.as_deref().unwrap_or(source),
                                    ticket: self.ticket,
                                    current: self.page,
                                    count: self.count,
                                    height: viewport - 10.0,
                                },
                            );
                            if let Some(page) = clicked {
                                self.turn_page(page);
                            }
                        });
                },
            );
            let remaining =
                (total - page_rail::WIDTH - 10.0 - ui.spacing().item_spacing.x).max(1.0);
            ui.allocate_ui_with_layout(
                vec2(remaining, pane_height),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_width(remaining);
                    self.canvas(ui, source, saved, viewport, true);
                },
            );
        });
    }

    fn canvas(
        &mut self,
        ui: &mut Ui,
        source: &Path,
        saved: Option<&Path>,
        viewport: f32,
        wide: bool,
    ) {
        Frame::new().fill(CANVAS).corner_radius(8).show(ui, |ui| {
            let width = ui.available_width();
            ui.set_width(width);
            Frame::new()
                .fill(PAPER)
                .inner_margin(egui::Margin::symmetric(10, 5))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        if wide {
                            let response = quiet(
                                ui,
                                if self.pages_hidden {
                                    "Show pages"
                                } else {
                                    "Hide pages"
                                },
                            );
                            if response.clicked() {
                                self.pages_hidden = !self.pages_hidden;
                            }
                            ui.separator();
                        }
                        if saved.is_some() {
                            ui.selectable_value(&mut self.saved, false, "Original");
                            ui.selectable_value(&mut self.saved, true, "Saved copy");
                        } else {
                            ui.label(RichText::new("Original").small().color(MUTED));
                        }
                        if ui
                            .add_enabled(
                                !self.inline.has_field(),
                                Button::new("Refresh").frame(false),
                            )
                            .on_hover_text("Reload the page from disk")
                            .clicked()
                        {
                            self.invalidate(self.page.max(1));
                        }
                    });
                });
            self.sync_document(source, saved);
            let wants_inline = self.inline.selected && !self.viewing && !self.saved;
            if wants_inline
                && self.image.is_some()
                && self.preview_digest.is_none()
                && self.preview_stamp.is_some()
            {
                // A non-edit preview did not need a byte identity. Reload
                // before allowing a hit box over it.
                self.invalidate(self.page.max(1));
            }
            let inline_key = if wants_inline {
                self.image
                    .as_ref()
                    .zip(self.preview_stamp)
                    .zip(self.preview_digest)
                    .map(|((image, stamp), digest)| inline_state::ViewKey {
                        path: source.to_owned(),
                        page: self.page,
                        ticket: self.ticket,
                        stamp,
                        digest,
                        pixels: image.size(),
                    })
            } else {
                None
            };
            self.inline.update(inline_key, ui.ctx());
            let height = (viewport - 83.0).clamp(150.0, 770.0);
            if let Some(image) = &self.image {
                let size = image.size_vec2();
                let width_scale = (width - 35.0).max(1.0) / size.x;
                if self.fit_width {
                    egui::ScrollArea::vertical()
                        .id_salt("fit-width-document")
                        .max_height(height)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            let layout = (size.y * width_scale + 25.0).max(height);
                            self.inline_dirty |= Self::paint_page(
                                ui,
                                vec2(ui.available_width(), layout),
                                image,
                                width_scale,
                                &mut self.inline,
                            );
                        });
                } else {
                    let scale = width_scale.min((height - 25.0).max(1.0) / size.y);
                    self.inline_dirty |=
                        Self::paint_page(ui, vec2(width, height), image, scale, &mut self.inline);
                }
            } else {
                let (stage, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
                let painter = ui.painter();
                let center = stage.center();
                if self.error.is_some() {
                    painter.text(
                        center - vec2(0.0, 10.0),
                        Align2::CENTER_CENTER,
                        "Preview unavailable",
                        FontId::proportional(17.0),
                        INK,
                    );
                    painter.text(
                        center + vec2(0.0, 14.0),
                        Align2::CENTER_CENTER,
                        "See preview help below.",
                        FontId::proportional(13.0),
                        MUTED,
                    );
                } else {
                    painter.text(
                        center,
                        Align2::CENTER_CENTER,
                        "Loading document preview…",
                        FontId::proportional(15.0),
                        MUTED,
                    );
                }
            }
            Frame::new()
                .fill(PAPER)
                .inner_margin(egui::Margin::symmetric(10, 5))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        if self.count > 0 {
                            if ui
                                .add_enabled(
                                    self.pending.is_none()
                                        && !self.inline.has_field()
                                        && self.page > 1,
                                    Button::new("Previous"),
                                )
                                .clicked()
                            {
                                self.turn_page(self.page - 1);
                            }
                            ui.label(
                                RichText::new(format!("Page {} of {}", self.page, self.count))
                                    .small()
                                    .strong(),
                            );
                            if ui
                                .add_enabled(
                                    self.pending.is_none()
                                        && !self.inline.has_field()
                                        && self.page < self.count,
                                    Button::new("Next"),
                                )
                                .clicked()
                            {
                                self.turn_page(self.page + 1);
                            }
                            ui.separator();
                            ui.selectable_value(&mut self.fit_width, false, "Fit page");
                            ui.selectable_value(&mut self.fit_width, true, "Fit width");
                        } else if let Some(error) = &self.error {
                            ui.label(RichText::new(preview_help(error)).small().color(MUTED))
                                .on_hover_text(error);
                        } else {
                            ui.spinner();
                            ui.label(RichText::new("Opening locally").small().color(MUTED));
                        }
                    });
                });
        });
        self.load(ui.ctx());
    }

    fn paint_page(
        ui: &mut Ui,
        area: egui::Vec2,
        image: &egui::TextureHandle,
        scale: f32,
        inline: &mut inline_state::State,
    ) -> bool {
        let (stage, _) = ui.allocate_exact_size(area, Sense::hover());
        let rect = Rect::from_center_size(stage.center(), image.size_vec2() * scale);
        let painter = ui.painter();
        painter.rect_filled(
            rect.translate(vec2(1.0, 4.0)).expand(1.0),
            2.0,
            Color32::from_black_alpha(20),
        );
        painter.rect_filled(rect, 1.0, PAPER);
        painter.image(
            image.id(),
            rect,
            Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        painter.rect_stroke(rect, 1.0, Stroke::new(1.0_f32, LINE), StrokeKind::Outside);
        inline.canvas(ui, rect)
    }
}

fn file_mark(path: &Path) -> Result<SourceMark> {
    let metadata = fs::metadata(path).context("Cannot read PDF source")?;
    ensure!(metadata.is_file(), "Choose a PDF file");
    Ok((metadata.len(), metadata.modified()?))
}

fn preview_help(error: &str) -> &'static str {
    if error.contains("Unlock the PDF")
        || error.contains("password-protected")
        || error.contains("may be locked")
    {
        "If this PDF is locked, use Protect → Unlock. For other issues, see details here."
    } else if error.contains("Install Poppler") {
        "Install Poppler for previews. You can still edit supported text without it."
    } else {
        "Refresh the preview or see details here. Preview errors do not change your PDF."
    }
}

fn snapshot_for_edit(path: &Path) -> Result<(tempfile::NamedTempFile, [u8; 32])> {
    const LIMIT: u64 = 128 * 1024 * 1024;
    let mut file = fs::File::open(path)?.take(LIMIT + 1);
    let mut snapshot = tempfile::Builder::new().suffix(".pdf").tempfile()?;
    let mut hasher = Sha256::new();
    let mut chunk = [0_u8; 65_536];
    let mut total = 0_u64;
    loop {
        let n = file.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        ensure!(
            total <= LIMIT,
            "Direct editing supports PDFs up to 128 MiB."
        );
        hasher.update(&chunk[..n]);
        snapshot.write_all(&chunk[..n])?;
    }
    snapshot.flush()?;
    Ok((snapshot, hasher.finalize().into()))
}

fn render(path: &Path, requested: u32, fingerprint: bool) -> Result<RenderedPage> {
    if !fingerprint {
        return render_at(path, requested, 720, PREVIEW_EDGE);
    }
    let stamp = file_mark(path)?;
    let (snapshot, digest) = snapshot_for_edit(path)?;
    // The renderer is given the exact private bytes that were hashed, not
    // a path that could be replaced with a same-length, same-mtime file.
    let mut frame = render_at(snapshot.path(), requested, 720, PREVIEW_EDGE)?;
    ensure!(
        file_mark(path)? == stamp,
        "The PDF changed while rendering. Refresh before editing."
    );
    frame.stamp = Some(stamp);
    frame.digest = Some(digest);
    Ok(frame)
}

fn render_at(
    path: &Path,
    requested: u32,
    _native_edge: u32,
    poppler_edge: u32,
) -> Result<RenderedPage> {
    let mark = file_mark(path)?;
    #[cfg(windows)]
    let native_error = match windows_preview::render(path, requested, _native_edge) {
        Ok((count, pixels)) => {
            ensure!(
                file_mark(path)? == mark,
                "The PDF changed while loading. Refresh the preview."
            );
            return Ok(RenderedPage {
                page: requested.min(count),
                count,
                pixels,
                stamp: Some(mark),
                digest: None,
            });
        }
        Err(error) => error,
    };
    let result = render_poppler(path, requested, poppler_edge);
    #[cfg(windows)]
    let result = result.with_context(|| format!("Windows preview also failed: {native_error:#}"));
    let mut rendered = result?;
    ensure!(
        file_mark(path)? == mark,
        "The PDF changed while loading. Refresh the preview."
    );
    rendered.stamp = Some(mark);
    Ok(rendered)
}

fn render_poppler(path: &Path, requested: u32, edge: u32) -> Result<RenderedPage> {
    let count = thumbnails::page_count(path)?;
    let page = requested.min(count);
    let thumb = thumbnails::render_pages(path, edge, &[page])?
        .pop()
        .context("The renderer returned no page")?;
    let pixels = image::RgbaImage::from_raw(thumb.width, thumb.height, thumb.rgba)
        .context("The renderer returned invalid pixels")?;
    Ok(RenderedPage {
        page,
        count,
        pixels,
        stamp: None,
        digest: None,
    })
}

fn section<R>(ui: &mut Ui, content: impl FnOnce(&mut Ui) -> R) -> R {
    Frame::new()
        .fill(PAPER)
        .corner_radius(8)
        .inner_margin(14)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            content(ui)
        })
        .inner
}

fn quiet(ui: &mut Ui, text: &str) -> egui::Response {
    ui.add(Button::new(RichText::new(text).color(MUTED)).frame(false))
}

fn destination(app: &mut Clerk, ui: &mut Ui) {
    ui.separator();
    let label = match app.job.tool {
        Tool::Compare => "Save HTML report",
        Tool::Jpg => "Export folder",
        Tool::Word | Tool::Excel | Tool::Slides | Tool::Html => "Save export",
        _ => "Save a copy",
    };
    ui.label(RichText::new(label).strong());
    if ui
        .add(
            TextEdit::singleline(&mut app.job.output)
                .hint_text("Choose a destination")
                .desired_width(f32::INFINITY)
                .margin(7),
        )
        .on_hover_text(&app.job.output)
        .changed()
    {
        app.status = None;
    }
    ui.horizontal_wrapped(|ui| {
        if ui.button("Choose where…").clicked() {
            app.save_as();
        }
        ui.label(
            RichText::new("Original stays unchanged")
                .small()
                .color(MUTED),
        );
    });
}

fn select_find_replace(app: &mut Clerk) {
    if app.job.tool != Tool::Replace {
        app.choose_tool(Tool::Replace);
    }
    app.edit_workspace.leave_inline();
    app.edit_workspace.find_focus = true;
    app.edit_workspace.confirm_find_switch = false;
    app.status = None;
}

fn find_switch_confirmation(app: &mut Clerk, ctx: &egui::Context) {
    if !app.edit_workspace.confirm_find_switch {
        return;
    }
    let prompt = egui::Modal::new(egui::Id::new("switch-to-find-replace")).show(ctx, |ui| {
        ui.set_max_width(360.0);
        ui.heading("Open Find & Replace?");
        ui.label("This discards typing that hasn’t been applied to the page. Any already-staged change stays in Direct edit.");
        let mut choice = None;
        ui.horizontal_wrapped(|ui| {
            if ui.button("Keep editing").clicked() {
                choice = Some(false);
            }
            if ui.button("Discard typing and switch").clicked() {
                choice = Some(true);
            }
        });
        choice
    });
    if prompt.inner == Some(true) {
        select_find_replace(app);
    } else if prompt.inner == Some(false) || prompt.should_close() {
        app.edit_workspace.confirm_find_switch = false;
    }
}

fn find_remedy(error: &str) -> Option<&'static str> {
    let error = error.to_ascii_lowercase();
    if error.contains("already exists") || error.contains("without overwriting") {
        Some("Choose a different filename under Save a copy. Existing files will not be replaced.")
    } else if error.contains("no editable match") || error.contains("no matching") {
        Some("Check case, spaces and selected pages. Try a shorter exact phrase. Scans and outlined text cannot be replaced.")
    } else if error.contains("encrypt") || error.contains("password") {
        Some("Use Protect → Unlock to make an unlocked copy, then open that copy.")
    } else if error.contains("glyph")
        || error.contains("encoding")
        || error.contains("cannot encode")
    {
        Some("Use characters already supported by the PDF’s font, or edit the original source document.")
    } else {
        None
    }
}

fn find_field(ui: &mut Ui, title: &str, hint: &str, value: &mut String, focus: bool) -> bool {
    let label = ui.label(RichText::new(title).strong());
    let response = ui
        .add(
            TextEdit::singleline(value)
                .hint_text(hint)
                .desired_width(ui.available_width())
                .margin(8),
        )
        .labelled_by(label.id);
    if focus {
        response.request_focus();
    }
    response.changed()
}

fn find_panel(app: &mut Clerk, ui: &mut Ui) {
    section(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Find & Replace")
                    .size(22.0)
                    .strong()
                    .color(INK),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let label = if app.edit_workspace.find_preview {
                    "Hide preview"
                } else {
                    "Show preview"
                };
                if ui
                    .button(label)
                    .on_hover_text("Preview is optional. You can replace text without it.")
                    .clicked()
                {
                    app.edit_workspace.find_preview = !app.edit_workspace.find_preview;
                }
            });
        });
        ui.label(
            RichText::new(
                "Change matching existing text in a new PDF. Case and spaces must match exactly.",
            )
            .small()
            .color(MUTED),
        );
        ui.add_space(6.0);

        let focus = std::mem::take(&mut app.edit_workspace.find_focus);
        let mut changed = false;
        if ui.available_width() >= 500.0 {
            ui.columns(2, |columns| {
                changed |= find_field(
                    &mut columns[0],
                    "Find",
                    "Exact text to find",
                    &mut app.job.find_text,
                    focus,
                );
                changed |= find_field(
                    &mut columns[1],
                    "Replace with",
                    "Leave blank to remove matches",
                    &mut app.job.replace_with,
                    false,
                );
            });
        } else {
            changed |= find_field(
                ui,
                "Find",
                "Exact text to find",
                &mut app.job.find_text,
                focus,
            );
            changed |= find_field(
                ui,
                "Replace with",
                "Leave blank to remove matches",
                &mut app.job.replace_with,
                false,
            );
        }

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            let label = ui.label(RichText::new("Pages (optional)").strong());
            changed |= ui
                .add(
                    TextEdit::singleline(&mut app.job.pages)
                        .hint_text("All pages")
                        .desired_width(105.0)
                        .margin(7),
                )
                .labelled_by(label.id)
                .changed();
            ui.label(
                RichText::new("For selected pages, enter numbers like 1,3,7.")
                    .small()
                    .color(MUTED),
            );
        });
        if changed {
            app.status = None;
        }
        ui.separator();
        ui.label(RichText::new("Save a copy").strong());
        ui.horizontal(|ui| {
            let width = (ui.available_width() - 116.0).max(80.0);
            if ui
                .add(
                    TextEdit::singleline(&mut app.job.output)
                        .hint_text("Choose a new PDF filename")
                        .desired_width(width)
                        .margin(7),
                )
                .on_hover_text(&app.job.output)
                .changed()
            {
                app.status = None;
            }
            if ui.button("Choose where…").clicked() {
                app.save_as();
            }
        });
        ui.label(
            RichText::new(
                "Save edited copy leaves the original and any existing output unchanged.",
            )
            .small()
            .color(MUTED),
        );
        if let Some(Err(error)) = &app.status {
            if let Some(remedy) = find_remedy(&format!("{error:#}")) {
                ui.add_space(4.0);
                ui.label(RichText::new(remedy).small().color(super::ERROR));
            }
        }
    });
}

fn inspector(app: &mut Clerk, ui: &mut Ui) {
    if app.job.tool == Tool::Replace && app.edit_workspace.inline_selected() {
        section(ui, |ui| {
            ui.label(RichText::new("DIRECT EDIT").small().strong().color(ACCENT));
            ui.label(
                RichText::new("Edit text on page")
                    .size(20.0)
                    .strong()
                    .color(INK),
            );
            ui.label(RichText::new("Select supported text on the original page. Apply a draft, then save a new copy.").small().color(MUTED));
            let state = &mut app.edit_workspace.inline;
            if let Some(notice) = state.transition_notice {
                ui.label(RichText::new(notice).small().color(MUTED));
            }
            if state.loading() {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Identifying editable text…");
                });
            } else if let Some(warning) = &state.warning {
                ui.label(RichText::new(warning).small().color(super::ERROR));
            } else if state.no_targets() {
                ui.label(RichText::new("No supported text runs on this page. Try Find & Replace for other searchable text.").small().color(MUTED));
            }
            if let Some(page) = state.staged_page() {
                ui.separator();
                ui.label(
                    RichText::new(format!("Unsaved text change · page {page}"))
                        .small()
                        .strong()
                        .color(ACCENT),
                );
                if ui.button("Discard staged change").clicked() {
                    state.discard();
                    app.status = None;
                }
            }
            ui.add_space(8.0);
            destination(app, ui);
        });
        return;
    }
    section(ui, |ui| {
        let (name, _, help) = app.job.tool.details();
        let heading = match tool_tab(app.job.tool) {
            Some(Tab::Convert) => "EXPORT OPTIONS",
            Some(Tab::Protect) => "SECURITY OPTIONS",
            Some(Tab::Tools) => "TOOL OPTIONS",
            _ => "EDIT CONTROLS",
        };
        ui.label(RichText::new(heading).small().strong().color(ACCENT));
        ui.label(RichText::new(name).size(20.0).strong().color(INK));
        if app.job.tool != Tool::Replace {
            ui.label(RichText::new(help).small().color(MUTED));
        } else {
            ui.label(
                RichText::new("Change existing searchable text. Not for scans.")
                    .small()
                    .color(MUTED),
            );
        }
        app.options(ui);
        if app.job.tool.has_page_selection() {
            if let Some(page) = app.edit_workspace.viewed_source_page() {
                if ui
                    .small_button(format!("Apply to just page {page}"))
                    .clicked()
                {
                    app.job.pages = page.to_string();
                    app.status = None;
                }
            }
        }
        ui.add_space(8.0);
        destination(app, ui);
    });
}

fn commands(app: &mut Clerk, ui: &mut Ui, tools: &[(Tool, &str)]) {
    for &(tool, label) in tools {
        let current = app.job.tool == tool;
        let button = Button::new(RichText::new(label).color(if current { ACCENT } else { INK }))
            .corner_radius(5);
        let button = if current {
            button.fill(SELECTED).stroke(Stroke::NONE)
        } else {
            button.frame(false)
        };
        if ui
            .add_enabled(!app.edit_workspace.inline.has_field(), button)
            .clicked()
            && !current
        {
            app.choose_tool(tool);
        }
    }
}

fn choose_inline_edit(app: &mut Clerk) {
    if app.job.tool != Tool::Replace {
        app.choose_tool(Tool::Replace);
    }
    app.edit_workspace.enter_inline();
    app.status = None;
}

fn choose_pdf_tool(app: &mut Clerk, tool: Tool) {
    if tool == Tool::Batch {
        let sources = app
            .job
            .inputs
            .first()
            .map(PathBuf::from)
            .into_iter()
            .collect();
        app.choose_tool(Tool::Batch);
        app.batch.queue_files(sources);
        app.drop_notice = Some("Review the batch queue. Nothing runs until you start it.".into());
    } else if tool == Tool::Replace {
        select_find_replace(app);
    } else if app.job.tool != tool || app.edit_workspace.viewing() {
        app.choose_tool(tool);
    }
}

fn pick_second_pdf(app: &mut Clerk) {
    #[cfg(not(test))]
    let selection = rfd::FileDialog::new()
        .set_title("Choose the other PDF version")
        .add_filter("PDF document", &["pdf"])
        .pick_file();
    #[cfg(test)]
    let selection = app.test_pdf_selection.take();
    if let Some(path) = selection {
        app.add_files(vec![path]);
    }
}

fn multi_pdf_inputs(app: &mut Clerk, ui: &mut Ui) {
    section(ui, |ui| {
        let compare = app.job.tool == Tool::Compare;
        ui.horizontal_wrapped(|ui| {
            let title = if compare {
                "PDF versions"
            } else {
                "PDFs to merge"
            };
            ui.label(RichText::new(title).size(16.0).strong().color(INK));
            if compare {
                if app.job.inputs.len() < 2 && ui.button("Choose second PDF…").clicked() {
                    pick_second_pdf(app);
                }
            } else if ui.button("Add PDFs…").clicked() {
                app.browse();
            }
        });
        if compare {
            ui.label(
                RichText::new(
                    "Before is the open PDF. Add the After version to create a visual HTML report.",
                )
                .small()
                .color(MUTED),
            );
        }
        let can_reorder = !app.edit_workspace.has_pending_inline_edit();
        ui.add_enabled_ui(can_reorder, |ui| app.input_list(ui));
        if !can_reorder {
            ui.label(
                RichText::new(
                    "Resume and save or discard the text draft before removing or reordering PDFs.",
                )
                .small()
                .color(MUTED),
            );
        }
    });
    ui.add_space(8.0);
}

fn ribbon(app: &mut Clerk, ui: &mut Ui, source: Option<&Path>) -> bool {
    let mut home = false;
    Frame::new()
        .fill(PAPER)
        .inner_margin(egui::Margin::symmetric(10, 6))
        .corner_radius(8)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                if let Some(source) = source {
                    Frame::new()
                        .fill(CANVAS)
                        .corner_radius(5)
                        .inner_margin(egui::Margin::symmetric(7, 3))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("PDF").small().strong().color(ACCENT));
                                let filename =
                                    source.file_name().unwrap_or_default().to_string_lossy();
                                let label = Label::new(RichText::new(filename).strong()).truncate();
                                ui.add_sized(
                                    vec2((ui.available_width() - 144.0).clamp(60.0, 245.0), 19.0),
                                    label,
                                )
                                .on_hover_text(source.display().to_string());
                            });
                        });
                } else {
                    ui.label(RichText::new("No document open").color(MUTED));
                }
                if ui
                    .add_enabled(
                        !app.edit_workspace.has_pending_inline_edit(),
                        Button::new("Open PDF…").frame(false),
                    )
                    .on_disabled_hover_text("Save or discard the current text draft before opening a different PDF.")
                    .clicked()
                {
                    app.pick_pdf_to_edit();
                }
                if let Some(source) = source {
                    if quiet(ui, "Copy source path").on_hover_text("Copy the open PDF’s path to the clipboard").clicked() {
                        ui.ctx().copy_text(source.to_string_lossy().into_owned());
                    }
                }
                if app.edit_workspace.inline.staged_page().is_some()
                    && (app.job.tool != Tool::Replace || !app.edit_workspace.inline_selected() || app.edit_workspace.viewing())
                    && ui.button("Resume text draft").on_hover_text("Return to the existing unsaved direct edit").clicked()
                {
                    choose_inline_edit(app);
                }
                let enabled = !app.edit_workspace.inline.has_field() && app.worker.is_none();
                if let Some(action) = app.edit_workspace.tool_search.show(ui, enabled) {
                    match action {
                        tool_search::SearchAction::EditTextOnPage => choose_inline_edit(app),
                        tool_search::SearchAction::Tool(tool) => choose_pdf_tool(app, tool),
                    }
                }
            });
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                home = ui
                    .add_enabled(
                        !app.edit_workspace.inline.has_field(),
                        Button::new("Home").frame(false),
                    )
                    .clicked();
                for (tab, name, default_tool) in [
                    (Tab::Edit, "Edit", Tool::Replace),
                    (Tab::Organize, "Organize", Tool::Select),
                    (Tab::Convert, "Convert", Tool::Word),
                    (Tab::View, "View", Tool::Replace),
                    (Tab::Protect, "Protect", Tool::Protect),
                    (Tab::Tools, "Tools", Tool::Optimize),
                ] {
                    let current = if app.edit_workspace.viewing {
                        Tab::View
                    } else {
                        tool_tab(app.job.tool).unwrap_or(Tab::Edit)
                    };
                    let selected = current == tab;
                    let label = if selected {
                        RichText::new(name).strong().color(ACCENT)
                    } else {
                        RichText::new(name).color(MUTED)
                    };
                    let response = ui.add_enabled(
                        !app.edit_workspace.inline.has_field(),
                        Button::new(label).frame(false),
                    );
                    if selected {
                        let bottom = response.rect.bottom() + 1.0;
                        ui.painter().line_segment(
                            [
                                egui::pos2(response.rect.left() + 5.0, bottom),
                                egui::pos2(response.rect.right() - 5.0, bottom),
                            ],
                            Stroke::new(2.0_f32, ACCENT),
                        );
                    }
                    if response.clicked() && !selected {
                        if tab == Tab::View {
                            app.edit_workspace.viewing = true;
                            app.edit_workspace.inline.close_field();
                        } else {
                            app.edit_workspace.leave_view();
                            // Returning from View within the same tool group
                            // should not reset the draft or destination.
                            if tool_tab(app.job.tool) != Some(tab) {
                                app.choose_tool(default_tool);
                                if tab == Tab::Edit {
                                    app.edit_workspace.enter_inline();
                                }
                            }
                        }
                    }
                }
            });
            if home {
                return;
            }
            ui.horizontal_wrapped(|ui| {
                if app.edit_workspace.viewing {
                    ui.label(
                        RichText::new("Read-only document view")
                            .small()
                            .color(MUTED),
                    );
                    return;
                }
                match tool_tab(app.job.tool).unwrap_or(Tab::Edit) {
                    Tab::Edit => {
                        let is_text = app.job.tool == Tool::Replace;
                        let inline = is_text && app.edit_workspace.inline_selected();
                        if ui.selectable_label(inline, "Edit text on page").clicked() && !inline {
                            choose_inline_edit(app);
                        }
                        if ui
                            .add(Button::new("Find & Replace").selected(is_text && !inline))
                            .on_hover_text("Replace exact text through the form. A page preview is not required.")
                            .clicked()
                            && (!is_text || inline)
                        {
                            if app.edit_workspace.inline.has_field() {
                                app.edit_workspace.confirm_find_switch = true;
                            } else {
                                select_find_replace(app);
                            }
                        }
                        commands(app, ui, &EDIT[1..]);
                    }
                    Tab::Organize => commands(app, ui, ORGANIZE),
                    Tab::Protect => commands(app, ui, PROTECT),
                    Tab::Convert => {
                        ui.label(RichText::new("OFFICE").small().strong().color(MUTED));
                        commands(app, ui, OFFICE_EXPORTS);
                        ui.separator();
                        ui.label(RichText::new("IMAGES & WEB").small().strong().color(MUTED));
                        commands(app, ui, OTHER_EXPORTS);
                    }
                    Tab::Tools => {
                        ui.label(RichText::new("THIS PDF").small().strong().color(MUTED));
                        commands(app, ui, DOCUMENT_TOOLS);
                        ui.separator();
                        ui.label(RichText::new("MULTIPLE FILES").small().strong().color(MUTED));
                        commands(app, ui, MULTI_DOCUMENT_TOOLS);
                        if ui.add_enabled(!app.edit_workspace.inline.has_field(), Button::new("Batch tools").frame(false))
                            .on_hover_text("Open the batch queue with the current PDF selected; no job starts automatically")
                            .clicked()
                        {
                            choose_pdf_tool(app, Tool::Batch);
                        }
                    }
                    Tab::View => {}
                }
            });
        });
    home
}

pub(super) fn show(app: &mut Clerk, ui: &mut Ui) {
    let before = app.job.inputs.first().map(PathBuf::from);
    if ribbon(app, ui, before.as_deref()) {
        app.edit_workspace.tool_search.close(ui.ctx());
        app.go_home();
        return;
    }
    if !supports(app.job.tool) {
        app.edit_workspace.tool_search.close(ui.ctx());
        return;
    }
    if app.job.tool != Tool::Replace {
        app.edit_workspace.leave_inline();
    }
    if app.job.tool != Tool::Replace {
        if let Some(notice) = app.edit_workspace.inline.transition_notice {
            ui.label(RichText::new(notice).small().color(MUTED));
        }
    }
    ui.add_space(8.0);
    let viewport = ui.available_height();
    let body_id = if app.job.tool == Tool::Replace
        && !app.edit_workspace.inline_selected()
        && !app.edit_workspace.viewing()
    {
        "find-replace-body"
    } else {
        "document-workspace-body"
    };
    egui::ScrollArea::vertical()
        .id_salt(body_id)
        .auto_shrink([false, false])
        .show(ui, |ui| body(app, ui, viewport));
    find_switch_confirmation(app, ui.ctx());
    if std::mem::take(&mut app.edit_workspace.inline_dirty) {
        app.status = None;
    }
    if let Some(path) = app.job.inputs.first().map(Path::new) {
        if let Some(texture) = app.edit_workspace.cover_for(path) {
            app.recents.remember_page_preview(path, texture);
        }
    }
}

fn body(app: &mut Clerk, ui: &mut Ui, viewport: f32) {
    if let Some(notice) = &app.drop_notice {
        ui.label(RichText::new(notice).small().color(ACCENT));
        ui.add_space(4.0);
    }
    let Some(source) = app.job.inputs.first().map(PathBuf::from) else {
        section(ui, |ui| {
            ui.add_space(22.0);
            ui.label(
                RichText::new("PDF WORKSPACE")
                    .small()
                    .strong()
                    .color(ACCENT),
            );
            let title = match tool_tab(app.job.tool) {
                Some(Tab::Convert) => "Convert a PDF",
                Some(Tab::Organize) => "Organize a PDF",
                Some(Tab::Protect) => "Protect a PDF",
                Some(Tab::Tools) => app.job.tool.details().0,
                _ => "Edit PDF",
            };
            ui.label(RichText::new(title).size(32.0).strong());
            ui.label(
                RichText::new(
                    "Open a document or drop a PDF here to start. Your original stays unchanged.",
                )
                .color(MUTED),
            );
            ui.add_space(10.0);
            if ui
                .add(
                    Button::new(RichText::new("Open PDF").strong().color(Color32::WHITE))
                        .fill(ACCENT),
                )
                .clicked()
            {
                app.browse();
            }
            ui.add_space(18.0);
        });
        return;
    };
    let saved = (app.job.tool.output_type() == "pdf" && matches!(app.status.as_ref(), Some(Ok(_))))
        .then(|| PathBuf::from(&app.job.output));
    if app.edit_workspace.viewing {
        app.edit_workspace.document(
            ui,
            &source,
            saved.as_deref(),
            viewport,
            ui.available_width() >= 810.0,
        );
        return;
    }
    if app.job.tool == Tool::Replace && !app.edit_workspace.inline_selected() {
        app.edit_workspace.sync_document(&source, saved.as_deref());
        app.edit_workspace.inline.update(None, ui.ctx());
        find_panel(app, ui);
        if app.edit_workspace.find_preview {
            ui.add_space(8.0);
            app.edit_workspace
                .document(ui, &source, saved.as_deref(), viewport, false);
        }
        return;
    }
    if app.job.tool == Tool::Select {
        section(ui, |ui| {
            ui.label(RichText::new("Organize pages").size(21.0).strong());
            ui.label(RichText::new(app.job.tool.details().2).small().color(MUTED));
            if app.organizer.show(ui, &source, &mut app.job.pages) {
                app.status = None;
            }
            app.options(ui);
            ui.add_space(8.0);
            destination(app, ui);
        });
        return;
    }
    if matches!(app.job.tool, Tool::Compare | Tool::Merge) {
        multi_pdf_inputs(app, ui);
        if app.job.inputs.first().map(Path::new) != Some(source.as_path()) {
            // Removing/reordering input versions may change the document
            // shown on the next frame. Never paint mismatched controls.
            return;
        }
    }
    let width = ui.available_width();
    if width >= 610.0 {
        // Keep the document dominant. At narrow windows the inspector stays
        // usable above the preview rather than squeezing both panes.
        let settings = (width * 0.29).clamp(232.0, 300.0);
        let canvas = width - settings - ui.spacing().item_spacing.x;
        let pane_height = viewport.clamp(180.0, 850.0);
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                vec2(canvas, pane_height),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_width(canvas);
                    app.edit_workspace.document(
                        ui,
                        &source,
                        saved.as_deref(),
                        viewport,
                        width >= 920.0,
                    );
                },
            );
            ui.allocate_ui_with_layout(vec2(settings, 0.0), Layout::top_down(Align::Min), |ui| {
                ui.set_width(settings);
                inspector(app, ui);
            });
        });
    } else {
        inspector(app, ui);
        ui.add_space(8.0);
        app.edit_workspace
            .document(ui, &source, saved.as_deref(), viewport, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Modifiers, PointerButton, RawInput, Shape};

    fn frame(app: &mut Clerk, ctx: &egui::Context, events: Vec<Event>) -> egui::FullOutput {
        frame_at(app, ctx, 960.0, events)
    }

    fn frame_at(
        app: &mut Clerk,
        ctx: &egui::Context,
        width: f32,
        events: Vec<Event>,
    ) -> egui::FullOutput {
        ctx.run(
            RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(width, 700.0))),
                events,
                ..Default::default()
            },
            |ctx| app.show(ctx),
        )
    }

    fn position(output: &egui::FullOutput, text: &str) -> Option<egui::Pos2> {
        output
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                Shape::Text(shape) if shape.galley.text() == text => {
                    Some(shape.visual_bounding_rect().center())
                }
                _ => None,
            })
    }

    fn click(app: &mut Clerk, ctx: &egui::Context, output: &egui::FullOutput, text: &str) {
        click_at(app, ctx, 960.0, output, text);
    }

    fn click_at(
        app: &mut Clerk,
        ctx: &egui::Context,
        width: f32,
        output: &egui::FullOutput,
        text: &str,
    ) {
        let pos = position(output, text).unwrap_or_else(|| panic!("Missing button: {text}"));
        let pointer = |pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        let _ = frame_at(
            app,
            ctx,
            width,
            vec![Event::PointerMoved(pos), pointer(true)],
        );
        let _ = frame_at(app, ctx, width, vec![pointer(false)]);
    }

    #[test]
    fn ribbon_tools_keep_the_document_and_open_real_second_pdf_and_batch_routes() -> Result<()> {
        let ctx = egui::Context::default();
        super::super::configure(&ctx);
        let folder = tempfile::tempdir()?;
        let before = folder.path().join("Before sample.pdf");
        let after = folder.path().join("After sample.pdf");
        fs::write(&before, b"synthetic first input")?;
        fs::write(&after, b"synthetic second input")?;
        let mut app = Clerk::default();
        app.open_pdf_for_editing(before.clone());

        let layout = frame(&mut app, &ctx, vec![]);
        assert!(position(&layout, "Search tools").is_some());
        click(&mut app, &ctx, &layout, "Tools");
        assert!(app.job.tool == Tool::Optimize);
        assert_eq!(
            app.job.inputs.first().map(Path::new),
            Some(before.as_path())
        );
        let layout = frame(&mut app, &ctx, vec![]);
        for label in [
            "Optimize PDF",
            "OCR a scan",
            "Compare PDFs",
            "Merge PDFs",
            "Batch tools",
        ] {
            assert!(position(&layout, label).is_some(), "{label} is missing");
        }
        click(&mut app, &ctx, &layout, "OCR a scan");
        assert!(app.job.tool == Tool::Ocr);
        assert_eq!(
            app.job.inputs.first().map(Path::new),
            Some(before.as_path())
        );
        assert!(app.job.output.ends_with("-searchable.pdf"));
        assert!(app.worker.is_none());

        let layout = frame(&mut app, &ctx, vec![]);
        click(&mut app, &ctx, &layout, "Compare PDFs");
        assert!(app.job.tool == Tool::Compare);
        assert_eq!(
            app.job.inputs.first().map(Path::new),
            Some(before.as_path())
        );
        assert_eq!(app.job.inputs.len(), 1);
        app.test_pdf_selection = Some(after.clone());
        let layout = frame(&mut app, &ctx, vec![]);
        assert!(position(&layout, "Choose second PDF…").is_some());
        click(&mut app, &ctx, &layout, "Choose second PDF…");
        assert_eq!(
            app.job.inputs.iter().map(Path::new).collect::<Vec<_>>(),
            [before.as_path(), after.as_path()]
        );
        assert!(app.job.output.ends_with("-comparison.html"));
        let layout = frame(&mut app, &ctx, vec![]);
        for label in ["Save HTML report", "Before", "After ", "Save report"] {
            assert!(position(&layout, label).is_some(), "{label} is missing");
        }
        assert!(app.worker.is_none());
        click(&mut app, &ctx, &layout, "Batch tools");
        assert!(app.job.tool == Tool::Batch);
        assert!(!app.batch.is_running());
        let layout = frame(&mut app, &ctx, vec![]);
        assert!(
            position(&layout, "Before sample.pdf").is_some(),
            "the original was not queued"
        );
        click(&mut app, &ctx, &layout, "Home");
        assert!(app.surface == super::super::Surface::Home);
        assert_eq!(fs::read(&before)?, b"synthetic first input");
        assert_eq!(fs::read(&after)?, b"synthetic second input");
        assert_eq!(fs::read_dir(folder.path())?.count(), 2);
        Ok(())
    }

    #[test]
    fn compact_find_replace_is_reachable_from_home_without_preview() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let html = folder.path().join("form.html");
        let source = folder.path().join("form.pdf");
        let destination = folder.path().join("form-edited.pdf");
        fs::write(&html, "<p>First DRAFT page.</p><p>Keep this line.</p>")?;
        the_clerk::html::html_to_pdf(&html, &source)?;
        let original = fs::read(&source)?;
        let mut app = Clerk {
            test_pdf_selection: Some(source.clone()),
            ..Clerk::default()
        };
        let ctx = egui::Context::default();
        super::super::configure(&ctx);
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, vec2(720.0, 520.0));
        let compact = |app: &mut Clerk, events: Vec<Event>| {
            ctx.run(
                RawInput {
                    screen_rect: Some(viewport),
                    events,
                    ..RawInput::default()
                },
                |ctx| app.show(ctx),
            )
        };
        let press = |app: &mut Clerk, output: &egui::FullOutput, text: &str| {
            let pos = position(output, text).unwrap_or_else(|| panic!("Missing control: {text}"));
            assert!(viewport.contains(pos), "{text} is outside the viewport");
            let event = |pressed| Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            };
            let _ = compact(app, vec![Event::PointerMoved(pos), event(true)]);
            compact(app, vec![event(false)])
        };
        let home = compact(&mut app, vec![]);
        let _ = press(&mut app, &home, "Open PDF");
        let editor = compact(&mut app, vec![]);
        assert!(app.edit_workspace.inline_selected());
        let _ = press(&mut app, &editor, "Find & Replace");
        assert!(!app.edit_workspace.inline_selected());
        assert!(!app.edit_workspace.find_preview);
        let form = compact(&mut app, vec![]);
        for text in [
            "Exact text to find",
            "Leave blank to remove matches",
            "Save a copy",
            "Save edited copy",
            "Enter the text to find.",
        ] {
            assert!(
                position(&form, text).is_some_and(|p| viewport.contains(p)),
                "{text} not visible"
            );
        }

        let _ = press(&mut app, &form, "Exact text to find");
        let input = compact(&mut app, vec![Event::Text("DRAFT".into())]);
        let _ = press(&mut app, &input, "Leave blank to remove matches");
        let form = compact(&mut app, vec![Event::Text("FINAL".into())]);
        assert_eq!(app.job.find_text, "DRAFT");
        assert_eq!(app.job.replace_with, "FINAL");
        assert!(!destination.exists());

        let _ = press(&mut app, &form, "Save edited copy");
        let worker = app.worker.take().context("Find & Replace didn't start")?;
        let status = worker.recv_timeout(std::time::Duration::from_secs(15))??;
        app.status = Some(Ok(status));
        let output = compact(&mut app, vec![]);
        assert!(position(&output, "Saved").is_some());
        let edited = lopdf::Document::load(&destination)?.extract_text(&[1])?;
        assert!(edited.contains("First FINAL page."), "{edited:?}");
        assert!(edited.contains("Keep this line."));
        assert_eq!(fs::read(&source)?, original);
        Ok(())
    }

    #[test]
    fn find_replace_explains_failures_without_asking_for_a_preview() {
        assert!(find_remedy("No editable match")
            .unwrap()
            .contains("shorter exact phrase"));
        assert!(find_remedy("Output already exists: copy.pdf")
            .unwrap()
            .contains("different filename"));
        assert!(find_remedy("Encrypted documents are not supported")
            .unwrap()
            .contains("Protect"));
        assert!(find_remedy("Unsupported glyph").unwrap().contains("font"));
    }

    #[test]
    fn document_ribbon_routes_edit_and_grouped_exports_and_view_keeps_draft() {
        let ctx = egui::Context::default();
        super::super::configure(&ctx);
        let folder = tempfile::tempdir().unwrap();
        let source = folder.path().join("Sample document.pdf");
        // The UI must remain navigable even without a renderer/valid preview.
        fs::write(&source, b"not a PDF").unwrap();
        let mut app = Clerk::default();
        app.open_pdf_for_editing(source.clone());
        let output = frame(&mut app, &ctx, vec![]);
        for name in [
            "Sample document.pdf",
            "Home",
            "Edit",
            "View",
            "Protect",
            "Find & Replace",
            "Save a copy",
        ] {
            assert!(position(&output, name).is_some(), "{name} not visible");
        }
        click(&mut app, &ctx, &output, "Convert");
        assert!(app.job.tool == Tool::Word);
        assert_eq!(
            app.job.inputs.first().map(Path::new),
            Some(source.as_path())
        );
        let output = frame(&mut app, &ctx, vec![]);
        for name in ["Word", "Excel", "PowerPoint", "JPG", "HTML"] {
            assert!(
                position(&output, name).is_some(),
                "{name} export not visible"
            );
        }
        click(&mut app, &ctx, &output, "Excel");
        assert!(app.job.tool == Tool::Excel);
        assert!(app.job.output.ends_with(".xlsx"));
        let output = frame(&mut app, &ctx, vec![]);
        click(&mut app, &ctx, &output, "Edit");
        app.job.find_text = "Keep this draft".into();
        app.job.pages = "1".into();
        app.job.output = folder
            .path()
            .join("Custom copy.pdf")
            .to_string_lossy()
            .into_owned();
        let output = frame(&mut app, &ctx, vec![]);
        click(&mut app, &ctx, &output, "View");
        assert!(app.edit_workspace.viewing());
        let output = frame(&mut app, &ctx, vec![]);
        assert!(position(&output, "Read-only document view").is_some());
        assert!(position(&output, "Save a copy").is_none());
        click(&mut app, &ctx, &output, "Edit");
        assert!(!app.edit_workspace.viewing());
        assert!(app.job.tool == Tool::Replace);
        assert_eq!(app.job.find_text, "Keep this draft");
        assert_eq!(app.job.pages, "1");
        assert!(app.job.output.ends_with("Custom copy.pdf"));
        assert_eq!(fs::read(&source).unwrap(), b"not a PDF");
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 1);
    }

    #[test]
    fn changing_document_rejects_stale_preview_and_resets_page() {
        let ctx = egui::Context::default();
        let mut workspace = EditWorkspace::default();
        let first = Path::new("first.pdf");
        let second = Path::new("second.pdf");
        workspace.sync_document(first, Some(second));
        workspace.saved = true;
        workspace.sync_document(first, Some(second));
        workspace.page = 3;
        let (sender, receiver) = mpsc::channel();
        workspace.pending = Some(PendingPage {
            ticket: workspace.ticket,
            page: 3,
            receiver,
        });
        workspace.sync_document(second, None);
        sender
            .send(Ok(RenderedPage {
                page: 3,
                count: 3,
                pixels: image::RgbaImage::new(1, 1),
                stamp: None,
                digest: None,
            }))
            .unwrap();
        workspace.poll(&ctx);
        assert_eq!(workspace.preview.as_deref(), Some(second));
        assert_eq!(workspace.page, 1);
        assert!(workspace.image.is_none() && workspace.pending.is_none());
    }

    #[test]
    fn unusable_previews_have_a_remedy_without_adding_an_edit_requirement() {
        assert!(preview_help("Unlock the PDF to preview it").contains("Protect → Unlock"));
        assert!(preview_help("Could not run pdfinfo. Install Poppler").contains("still edit"));
    }

    #[test]
    fn wide_pages_rail_navigates_without_changing_edit_pages() {
        let ctx = egui::Context::default();
        super::super::configure(&ctx);
        let folder = tempfile::tempdir().unwrap();
        let source = folder.path().join("Document.pdf");
        fs::write(&source, b"fixture, preview supplied by test").unwrap();
        let mut app = Clerk::default();
        app.open_pdf_for_editing(source.clone());
        app.edit_workspace.sync_document(&source, None);
        app.edit_workspace.count = 3;
        app.edit_workspace.image = Some(ctx.load_texture(
            "page-test",
            egui::ColorImage::new([20, 28], Color32::WHITE),
            egui::TextureOptions::LINEAR,
        ));
        assert!(app.edit_workspace.cover_for(&source).is_some());
        assert!(app
            .edit_workspace
            .cover_for(Path::new("elsewhere.pdf"))
            .is_none());
        let ticket = app.edit_workspace.ticket;
        app.job.pages = "3".into();
        let output = frame_at(&mut app, &ctx, 1280.0, vec![]);
        assert!(position(&output, "Hide pages").is_some());
        click_at(&mut app, &ctx, 1280.0, &output, "Page 2");
        assert_eq!(app.edit_workspace.page, 2);
        assert_eq!(app.edit_workspace.ticket, ticket);
        assert_eq!(app.job.pages, "3");
        assert!(app.edit_workspace.cover_for(&source).is_none());
        let output = frame_at(&mut app, &ctx, 1280.0, vec![]);
        click_at(&mut app, &ctx, 1280.0, &output, "Hide pages");
        assert!(app.edit_workspace.pages_hidden);
        let output = frame_at(&mut app, &ctx, 1280.0, vec![]);
        assert!(position(&output, "Page 3").is_none());
        assert_eq!(
            fs::read(&source).unwrap(),
            b"fixture, preview supplied by test"
        );
    }
}

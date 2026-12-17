#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

//! Native, local-first interface. Each job uses the exact same argument parser
//! and file handling as the CLI; the GUI never shells out to another Clerk.

use std::path::{Path, PathBuf};
use std::sync::{
    mpsc::{self, Receiver, TryRecvError},
    OnceLock,
};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use eframe::egui::{
    self, vec2, Align, Button, Color32, Frame, Label, Layout, RichText, ScrollArea, Stroke,
    TextEdit, Ui,
};
use rfd::FileDialog;

mod gui_batch;
mod gui_edit_workspace;
mod gui_home;
mod gui_organizer;
mod gui_prereqs;
mod gui_recent;

use gui_theme::{
    install as configure, CHARCOAL as INK, DISABLED, ERROR, ERROR_FILL, FOREST as ACCENT,
    FOREST_ACTIVE, FOREST_HOVER, HOVER, IVORY as CANVAS, LINE, MUTED, SAGE as SELECTED,
    SURFACE as SHEET,
};
use the_clerk::ui_theme as gui_theme;
// The native icon and the in-app mark use the same user-approved bundled raster.
fn clerk_icon() -> &'static egui::IconData {
    static ICON: OnceLock<egui::IconData> = OnceLock::new();
    ICON.get_or_init(|| {
        let image = image::load_from_memory_with_format(
            include_bytes!("../../assets/the-clerk.png"),
            image::ImageFormat::Png,
        )
        .expect("bundled logo must be valid PNG")
        .into_rgba8();
        let (width, height) = image.dimensions();
        egui::IconData {
            rgba: image.into_raw(),
            width,
            height,
        }
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tool {
    Optimize,
    Merge,
    Select,
    Rotate,
    Crop,
    Number,
    Watermark,
    Replace,
    Jpg,
    Word,
    Slides,
    Excel,
    Html,
    FromJpg,
    FromOffice,
    FromHtml,
    Compare,
    Redact,
    Protect,
    Unlock,
    Signature,
    ResizeImage,
    ConvertImage,
    CompressImage,
    RemoveBackground,
    Ocr,
    ImagePreset,
    Batch,
}

const GROUPS: &[(&str, &[Tool])] = &[
    (
        "PDF TOOLS",
        &[
            Tool::Optimize,
            Tool::Merge,
            Tool::Select,
            Tool::Rotate,
            Tool::Crop,
            Tool::Number,
            Tool::Watermark,
            Tool::Replace,
            Tool::Ocr,
        ],
    ),
    (
        "EXPORT PDF",
        &[Tool::Jpg, Tool::Word, Tool::Slides, Tool::Excel, Tool::Html],
    ),
    (
        "CREATE PDF",
        &[Tool::FromJpg, Tool::FromOffice, Tool::FromHtml],
    ),
    (
        "REVIEW & SECURITY",
        &[
            Tool::Compare,
            Tool::Redact,
            Tool::Protect,
            Tool::Unlock,
            Tool::Signature,
        ],
    ),
    (
        "IMAGE TOOLS",
        &[
            Tool::ResizeImage,
            Tool::ConvertImage,
            Tool::CompressImage,
            Tool::RemoveBackground,
            Tool::ImagePreset,
        ],
    ),
    ("WORKFLOWS", &[Tool::Batch]),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum ImageFileType {
    Jpeg,
    Png,
    Webp,
    Bmp,
}

impl ImageFileType {
    const ALL: [Self; 4] = [Self::Jpeg, Self::Png, Self::Webp, Self::Bmp];

    fn name(self) -> &'static str {
        match self {
            Self::Jpeg => "JPEG",
            Self::Png => "PNG",
            Self::Webp => "WebP",
            Self::Bmp => "BMP",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
            Self::Webp => "webp",
            Self::Bmp => "bmp",
        }
    }

    fn from_path(path: &Path) -> Option<Self> {
        let value = path.extension()?.to_str()?;
        Self::ALL.into_iter().find(|kind| {
            value.eq_ignore_ascii_case(kind.extension())
                || (*kind == Self::Jpeg && value.eq_ignore_ascii_case("jpeg"))
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SizePreset {
    Photo50,
    Image20,
}

impl SizePreset {
    fn argument(self) -> &'static str {
        match self {
            Self::Photo50 => "photo50",
            Self::Image20 => "image20",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Photo50 => "jpg",
            Self::Image20 => "webp",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Photo50 => "Photo under 50 KB",
            Self::Image20 => "Image under 20 KB",
        }
    }
}

impl Tool {
    /// Name, CLI verb, guidance for the selected tool.
    fn details(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Optimize => ("Optimize PDF", "optimize", "Keep the original image quality. Already compressed files may not get smaller."),
            Self::Merge => ("Merge PDFs", "merge", "Combine two or more PDFs in the order shown below."),
            Self::Select => ("Organize pages", "select-pages", "Reorder or remove pages in a new copy. Document-level bookmarks and attachments are not carried over."),
            Self::Rotate => ("Rotate pages", "rotate", "Choose a clockwise rotation for the entire PDF or just selected pages."),
            Self::Crop => ("Crop pages", "crop", "Trim the visible area by setting how much to remove from each edge. Cropping does not remove hidden content."),
            Self::Number => ("Page numbers", "number-pages", "Put a page number at the bottom center of each selected page."),
            Self::Watermark => ("Watermark", "watermark", "Add diagonal text to the selected pages, such as DRAFT or CONFIDENTIAL."),
            Self::Replace => ("Find & replace", "replace-text", "Replace existing text in supported PDFs. Scans and some fonts aren't supported. Text isn't reshaped or reflowed."),
            Self::Jpg => ("PDF to JPG", "pdf-to-jpg", "Save one JPG per page using Poppler. Higher resolutions produce larger images."),
            Self::Word => ("PDF to Word", "pdf-to-docx", "Export editable text to DOCX with Poppler (pdftotext). No images, original layout or OCR."),
            Self::Slides => ("PDF to PowerPoint", "pdf-to-pptx", "Create one image per slide with Poppler (pdftoppm). Slide text will not be editable."),
            Self::Excel => ("PDF to Excel", "pdf-to-xlsx", "Estimate text columns with Poppler (pdftotext), one sheet per page. Check results before use. No OCR."),
            Self::Html => ("PDF to HTML", "pdf-to-html", "Export searchable text with page breaks via Poppler (pdftotext). No images or OCR."),
            Self::FromJpg => ("JPG to PDF", "jpg-to-pdf", "Each image becomes a page in the order shown. Original photo metadata is kept."),
            Self::FromOffice => ("Office to PDF", "office-to-pdf", "DOCX and PPTX use local LibreOffice. XLSX exports cell values as text and may include hidden rows and columns."),
            Self::FromHtml => ("HTML to PDF", "html-to-pdf", "Import UTF-8 text, headings and lists. Western European text only. No CSS, scripts or images."),
            Self::Compare => ("Compare PDFs", "compare", "Create an HTML report showing visual changes between two PDF versions. Requires Poppler."),
            Self::Redact => ("Redact area", "redact", "Cover a rectangle and flatten every page into images, removing selectable text and interactive elements. Check the saved copy before sharing."),
            Self::Protect => ("Protect PDF", "protect", "Encrypt a new copy with passwords. Keep both passwords somewhere safe."),
            Self::Unlock => ("Unlock PDF", "unlock", "Save a copy without password protection. You need a valid password for the original."),
            Self::Signature => ("Typed signature", "stamp-signature", "Place a typed name at the lower right. This is not a digital signature and does not verify identity."),
            Self::ResizeImage => ("Resize image", "resize-image", "Fit the image within a pixel size without distorting it, or stretch to exact dimensions."),
            Self::ConvertImage => ("Convert image", "convert-image", "Save a copy in JPEG, PNG, WebP or BMP. Converting may remove metadata."),
            Self::CompressImage => ("Compress image", "compress-image", "Set an upper limit for the file size. If the limit can't be met, no file is written."),
            Self::RemoveBackground => ("Remove background", "remove-background", "Make a plain, edge-connected JPEG or PNG background transparent. Best for solid colors, not complex scenes."),
            Self::Ocr => ("Searchable PDF (OCR)", "ocr", "Recognize text on scanned pages with local OCRmyPDF and Tesseract. Pages with existing text are skipped."),
            Self::ImagePreset => ("Size presets", "image-preset", "Save a copy below a common upload limit. The tool may shrink the dimensions to meet it."),
            Self::Batch => ("Batch processing", "batch", "Apply the same tool to several files, with per-file progress and cancellation."),
        }
    }

    fn input(self) -> (&'static str, &'static [&'static str]) {
        match self {
            Self::FromJpg => ("JPEG images", &["jpg", "jpeg"]),
            Self::FromOffice => ("Office document", &["docx", "pptx", "xlsx"]),
            Self::FromHtml => ("HTML file", &["html", "htm"]),
            Self::Merge | Self::Compare => ("PDF files", &["pdf"]),
            Self::ResizeImage | Self::ConvertImage | Self::CompressImage | Self::ImagePreset => {
                ("image file", &["jpg", "jpeg", "png", "webp", "bmp"])
            }
            Self::RemoveBackground => ("image file", &["jpg", "jpeg", "png"]),
            Self::Batch => ("files", &[]),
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
        matches!(self, Self::Merge | Self::FromJpg | Self::Compare)
    }

    fn has_page_selection(self) -> bool {
        matches!(
            self,
            Self::Select
                | Self::Rotate
                | Self::Crop
                | Self::Number
                | Self::Watermark
                | Self::Replace
                | Self::Redact
                | Self::Signature
        )
    }

    fn output_type(self) -> &'static str {
        match self {
            Self::Jpg => "folder",
            Self::Word => "docx",
            Self::Slides => "pptx",
            Self::Excel => "xlsx",
            Self::Html | Self::Compare => "html",
            Self::RemoveBackground => "png",
            _ => "pdf",
        }
    }

    fn suggest(self, first: &Path, extension: &str) -> PathBuf {
        let stem = first.file_stem().unwrap_or_default().to_string_lossy();
        let suffix = match self {
            Self::Optimize => "-optimized",
            Self::Merge => "-merged",
            Self::Select => "-selected",
            Self::Rotate => "-rotated",
            Self::Crop => "-cropped",
            Self::Number => "-numbered",
            Self::Watermark => "-watermarked",
            Self::Replace => "-edited",
            Self::Compare => "-comparison",
            Self::Redact => "-redacted",
            Self::Protect => "-protected",
            Self::Unlock => "-unlocked",
            Self::Signature => "-signature",
            Self::ResizeImage => "-resized",
            Self::ConvertImage => "-converted",
            Self::CompressImage => "-compressed",
            Self::RemoveBackground => "-transparent",
            Self::Ocr => "-searchable",
            Self::ImagePreset => {
                if extension == "jpg" {
                    "-photo50"
                } else {
                    "-image20"
                }
            }
            Self::Jpg => return first.with_file_name(format!("{stem}-pages")),
            _ => "",
        };
        first.with_file_name(format!("{stem}{suffix}.{extension}"))
    }
}

struct Job {
    tool: Tool,
    inputs: Vec<String>,
    output: String,
    pages: String,
    degrees: u16,
    dpi: u32,
    margins: [f64; 4],
    first_number: u32,
    watermark: String,
    find_text: String,
    replace_with: String,
    redaction: [f64; 4],
    redact_dpi: u32,
    password: String,
    owner_password: String,
    signature: String,
    image_type: ImageFileType,
    pixels: [u32; 2],
    stretch_image: bool,
    target_kb: f64,
    compress_resize: bool,
    background_tolerance: u8,
    background_color: String,
    ocr_language: String,
    ocr_dpi: u32,
    ocr_deskew: bool,
    size_preset: SizePreset,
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
            margins: [0.0; 4],
            first_number: 1,
            watermark: String::new(),
            find_text: String::new(),
            replace_with: String::new(),
            redaction: [0.0; 4],
            redact_dpi: 144,
            password: String::new(),
            owner_password: String::new(),
            signature: String::new(),
            image_type: ImageFileType::Png,
            pixels: [1200, 1200],
            stretch_image: false,
            target_kb: 200.0,
            compress_resize: false,
            background_tolerance: the_clerk::background::DEFAULT_TOLERANCE,
            background_color: String::new(),
            ocr_language: "eng".into(),
            ocr_dpi: 300,
            ocr_deskew: false,
            size_preset: SizePreset::Photo50,
        }
    }
}

struct Secret(Vec<u8>);

impl Secret {
    fn take(field: &mut String) -> Self {
        Self(std::mem::take(field).into_bytes())
    }

    fn value(&self) -> &str {
        std::str::from_utf8(&self.0).expect("a String is always UTF-8")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.fill(0);
        std::hint::black_box(&mut self.0);
    }
}

impl Job {
    fn replace_text_issue(&self) -> Option<&'static str> {
        if self.find_text.is_empty() {
            Some("Enter the text to find.")
        } else if [&self.find_text, &self.replace_with]
            .into_iter()
            .any(|text| text.chars().take(257).count() > 256 || text.chars().any(char::is_control))
        {
            Some("Use up to 256 characters in each field, without control characters.")
        } else if self.find_text == self.replace_with {
            Some("Find and replacement text are identical.")
        } else {
            None
        }
    }

    fn output_type(&self) -> &'static str {
        if self.tool == Tool::ImagePreset {
            return self.size_preset.extension();
        }
        if matches!(
            self.tool,
            Tool::ResizeImage | Tool::ConvertImage | Tool::CompressImage
        ) {
            self.image_type.extension()
        } else {
            self.tool.output_type()
        }
    }

    fn refresh_output(&mut self) {
        self.output = self.inputs.first().map_or_else(String::new, |first| {
            self.tool
                .suggest(Path::new(first), self.output_type())
                .to_string_lossy()
                .into_owned()
        });
    }

    fn match_source_image_format(&mut self) {
        if matches!(self.tool, Tool::ResizeImage | Tool::CompressImage) {
            if let Some(kind) = self
                .inputs
                .first()
                .and_then(|source| ImageFileType::from_path(Path::new(source)))
            {
                self.image_type = kind;
            }
        }
    }

    fn switch(&mut self, tool: Tool) {
        self.clear_passwords();
        self.tool = tool;
        self.inputs.retain(|input| tool.accepts(Path::new(input)));
        if !tool.multiple() {
            self.inputs.truncate(1);
        }
        if tool == Tool::Compare {
            self.inputs.truncate(2);
        }
        self.pages.clear();
        self.match_source_image_format();
        self.refresh_output();
    }

    fn add(&mut self, files: Vec<PathBuf>) -> Result<()> {
        ensure!(!files.is_empty(), "Choose a local file.");
        ensure!(
            self.tool.multiple() || files.len() == 1,
            "Choose one file at a time for this tool."
        );
        ensure!(
            self.tool != Tool::Compare || self.inputs.len() + files.len() <= 2,
            "Choose exactly two PDFs. Remove one to choose a different file."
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
            self.clear_passwords();
        }
        let fresh = self.inputs.is_empty();
        self.inputs.append(&mut selected);
        if fresh && !preserve_destination {
            self.match_source_image_format();
            self.refresh_output();
        }
        Ok(())
    }

    fn clear_passwords(&mut self) {
        drop(Secret::take(&mut self.password));
        drop(Secret::take(&mut self.owner_password));
    }

    fn validate_paths(&self) -> Result<()> {
        ensure!(!self.inputs.is_empty(), "Choose an input file.");
        ensure!(
            self.tool != Tool::Merge || self.inputs.len() >= 2,
            "Choose at least two PDFs to merge."
        );
        ensure!(
            self.tool != Tool::Compare || self.inputs.len() == 2,
            "Choose two PDFs to compare."
        );
        ensure!(!self.output.trim().is_empty(), "Choose a destination.");
        if self.tool != Tool::Jpg {
            let ext = self.output_type();
            ensure!(
                Path::new(&self.output)
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case(ext)
                        || (ext == "jpg" && e.eq_ignore_ascii_case("jpeg"))),
                "Choose a filename ending in .{ext}."
            );
        }
        Ok(())
    }

    fn args(&self) -> Result<Vec<String>> {
        self.validate_paths()?;
        let mut args = vec![self.tool.details().1.to_owned()];
        if self.tool == Tool::Compare {
            args.extend_from_slice(&self.inputs);
            args.push(self.output.clone());
            return Ok(args);
        }
        if self.tool.multiple() {
            args.push(self.output.clone());
            args.extend_from_slice(&self.inputs);
            return Ok(args);
        }
        args.push(self.inputs[0].clone());
        args.push(self.output.clone());
        match self.tool {
            Tool::Jpg => args.push(self.dpi.to_string()),
            Tool::Rotate => args.push(self.degrees.to_string()),
            Tool::Crop => {
                ensure!(
                    self.margins
                        .iter()
                        .all(|value| value.is_finite() && *value >= 0.0),
                    "Use finite, nonnegative crop margins."
                );
                ensure!(
                    self.margins.iter().any(|value| *value > 0.0),
                    "Enter a margin for at least one edge."
                );
                args.extend(self.margins.map(|value| value.to_string()));
            }
            Tool::Number => {
                ensure!(
                    self.first_number > 0,
                    "The starting number must be at least 1."
                );
                args.push(self.first_number.to_string());
            }
            Tool::Watermark => {
                let text = self.watermark.trim();
                ensure!(!text.is_empty(), "Enter the watermark text.");
                ensure!(
                    text.chars().count() <= 120,
                    "Use 120 characters or fewer for the watermark."
                );
                args.push(text.to_owned());
            }
            Tool::Replace => {
                if let Some(issue) = self.replace_text_issue() {
                    bail!("{issue}");
                }
                args.push(self.find_text.clone());
                args.push(self.replace_with.clone());
            }
            Tool::Redact => {
                ensure!(
                    self.redaction
                        .iter()
                        .all(|value| value.is_finite() && *value >= 0.0)
                        && self.redaction[2] > 0.0
                        && self.redaction[3] > 0.0,
                    "Set a nonnegative position and positive redaction width and height."
                );
                args.extend(self.redaction.map(|value| value.to_string()));
                args.push(self.redact_dpi.to_string());
            }
            Tool::Protect | Tool::Unlock => bail!("Use the private password fields."),
            Tool::Signature => {
                let name = self.signature.trim();
                ensure!(!name.is_empty(), "Enter the name to stamp.");
                ensure!(
                    name.chars().count() <= 64,
                    "Use 64 characters or fewer for the signature."
                );
                args.push(name.to_owned());
                if self.pages.trim().is_empty() {
                    args.push("1".into());
                }
            }
            Tool::ResizeImage => {
                ensure!(
                    self.pixels
                        .iter()
                        .all(|pixels| (1..=16_383).contains(pixels)),
                    "Use a width and height from 1 to 16,383 pixels."
                );
                args.extend(self.pixels.map(|pixels| pixels.to_string()));
                args.push(if self.stretch_image { "stretch" } else { "fit" }.into());
            }
            Tool::ConvertImage => args.push(self.output_type().into()),
            Tool::CompressImage => {
                ensure!(
                    self.target_kb.is_finite() && self.target_kb >= 0.001,
                    "Enter a maximum size of at least 0.001 KB."
                );
                args.push(format!("{:.3}", self.target_kb));
                if self.compress_resize {
                    args.push("resize".into());
                }
            }
            Tool::RemoveBackground => {
                args.push(self.background_tolerance.to_string());
                let color = self.background_color.trim();
                if !color.is_empty() {
                    the_clerk::background::parse_hex_color(color)?;
                    args.push(color.to_owned());
                }
            }
            Tool::Ocr => {
                ensure!(
                    !self.ocr_language.trim().is_empty(),
                    "Enter an installed OCR language code."
                );
                args.push(self.ocr_language.trim().to_owned());
                args.push(self.ocr_dpi.to_string());
                if self.ocr_deskew {
                    args.push("deskew".into());
                }
            }
            Tool::ImagePreset => args.push(self.size_preset.argument().into()),
            Tool::Batch => bail!("Use the batch queue."),
            Tool::Select => {
                ensure!(
                    !self.pages.trim().is_empty(),
                    "List the pages to keep, for example 3,1,2."
                );
            }
            _ => {}
        }
        if self.tool.has_page_selection() && !self.pages.trim().is_empty() {
            args.push(self.pages.clone());
        }
        Ok(args)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Surface {
    #[default]
    Home,
    Workspace,
}

#[derive(Default)]
enum ToolRail {
    #[default]
    FollowTool,
    Open(usize),
    Closed,
}

#[derive(Default)]
struct JobSuccess {
    note: Option<String>,
}

#[derive(Default)]
struct Clerk {
    surface: Surface,
    job: Job,
    edit_workspace: gui_edit_workspace::EditWorkspace,
    #[cfg(test)]
    test_pdf_selection: Option<PathBuf>,
    worker: Option<Receiver<Result<JobSuccess>>>,
    status: Option<Result<JobSuccess>>,
    close_when_done: bool,
    tool_rail: ToolRail,
    home_all_tools: bool,
    home: gui_home::State,
    logo: Option<egui::TextureHandle>,
    organizer: gui_organizer::Organizer,
    batch: gui_batch::BatchPanel,
    recents: gui_recent::RecentFiles,
    prerequisites: gui_prereqs::Panel,
    batch_close: bool,
    drop_notice: Option<String>,
}

impl Clerk {
    fn choose_tool(&mut self, tool: Tool) {
        self.surface = Surface::Workspace;
        self.edit_workspace.leave_view();
        self.job.switch(tool);
        self.organizer.reset();
        self.tool_rail = ToolRail::FollowTool;
        self.status = None;
        self.drop_notice = None;
    }

    fn go_home(&mut self) {
        self.surface = Surface::Home;
        self.edit_workspace.leave_view();
        self.tool_rail = ToolRail::FollowTool;
        self.drop_notice = None;
        if matches!(self.status, Some(Err(_))) {
            self.status = None;
        }
    }

    fn open_pdf_for_editing(&mut self, path: PathBuf) {
        if self.edit_workspace.has_pending_inline_edit() {
            if self.job.inputs.first().map(Path::new) == Some(path.as_path()) {
                // Opening the same document from Home simply resumes its edit.
                if self.job.tool != Tool::Replace {
                    self.choose_tool(Tool::Replace);
                }
                self.surface = Surface::Workspace;
                self.edit_workspace.enter_inline();
            } else {
                self.status = Some(Err(anyhow::anyhow!(
                    "Resume the current edit, then save or discard it before opening another PDF."
                )));
            }
            return;
        }
        self.choose_tool(Tool::Replace);
        self.edit_workspace.enter_inline();
        self.add_files(vec![path]);
    }

    fn pick_pdf_to_edit(&mut self) {
        #[cfg(not(test))]
        let path = FileDialog::new()
            .add_filter("PDF document", &["pdf"])
            .pick_file();
        #[cfg(test)]
        let path = self.test_pdf_selection.take();
        if let Some(path) = path {
            self.open_pdf_for_editing(path);
        }
    }

    fn add_files(&mut self, files: Vec<PathBuf>) {
        let previous_count = if self.job.tool.multiple() {
            self.job.inputs.len()
        } else {
            0
        };
        let result = self.job.add(files);
        if result.is_ok() {
            self.recents.record(
                self.job.inputs[previous_count..]
                    .iter()
                    .map(PathBuf::from)
                    .collect(),
            );
            if self.job.tool == Tool::Select {
                self.organizer.reset();
            }
        }
        self.status = result.err().map(Err);
    }

    fn reopen_recent(&mut self, path: PathBuf) {
        if self.surface == Surface::Home && Tool::Replace.accepts(&path) {
            self.open_pdf_for_editing(path);
            return;
        }
        // A full comparison already holds two inputs. A recent file can be
        // opened in its own task rather than quietly replacing either side.
        if (self.job.tool == Tool::Compare && self.job.inputs.len() == 2)
            || self.job.tool == Tool::Batch
        {
            self.choose_tool(Tool::Optimize);
        }
        self.drop_files(vec![path]);
        if self.status.is_none() {
            self.drop_notice =
                Some("Loaded a recent file. Nothing runs until you start it.".into());
        }
    }

    fn drop_files(&mut self, mut files: Vec<PathBuf>) {
        if self.edit_workspace.has_pending_inline_edit() {
            self.status = Some(Err(anyhow::anyhow!(
                "Save or discard the current text edit before dropping another file."
            )));
            return;
        }
        let opening_from_home = self.surface == Surface::Home;
        if opening_from_home
            && files.len() == 1
            && !files[0].is_dir()
            && Tool::Replace.accepts(&files[0])
        {
            self.open_pdf_for_editing(files.remove(0));
            return;
        }
        let previous = if opening_from_home {
            Tool::Optimize
        } else {
            self.job.tool
        };
        match route_drop(previous, &files) {
            Ok(tool) => {
                if opening_from_home || tool != previous {
                    self.choose_tool(tool);
                    self.drop_notice = Some(format!(
                        "Opened {} for these files. Nothing runs until you start it.",
                        tool.details().0
                    ));
                } else {
                    self.drop_notice = None;
                }
                if tool == Tool::Batch {
                    self.batch.queue_files(files);
                } else {
                    self.add_files(files);
                }
            }
            Err(error) => self.status = Some(Err(error)),
        }
    }

    fn browse(&mut self) {
        if self.job.tool == Tool::Batch {
            self.batch.browse();
            return;
        }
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
            let ext = self.job.output_type();
            if let Some(name) = output.file_name() {
                dialog = dialog.set_file_name(name.to_string_lossy());
            }
            let extensions: &[&str] = if ext == "jpg" {
                &["jpg", "jpeg"]
            } else {
                &[ext]
            };
            dialog
                .add_filter(ext.to_uppercase(), extensions)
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
        let inline = self.job.tool == Tool::Replace && self.edit_workspace.inline_selected();
        let run: Box<dyn FnOnce() -> Result<JobSuccess> + Send> = match self.job.tool {
            Tool::Replace if inline => {
                self.job.validate_paths()?;
                self.edit_workspace
                    .inline_save(Path::new(&self.job.inputs[0]), Path::new(&self.job.output))?
            }
            Tool::Replace => {
                self.job.validate_paths()?;
                if let Some(issue) = self.job.replace_text_issue() {
                    bail!("{issue}");
                }
                let pages = if self.job.pages.trim().is_empty() {
                    Vec::new()
                } else {
                    the_clerk::parse_pages(&self.job.pages)?
                };
                let input = PathBuf::from(&self.job.inputs[0]);
                let output = PathBuf::from(&self.job.output);
                let find = self.job.find_text.clone();
                let replacement = self.job.replace_with.clone();
                Box::new(move || {
                    let count = the_clerk::text_edit::replace_text(
                        &input,
                        &output,
                        &find,
                        &replacement,
                        &pages,
                    )?;
                    let noun = if count == 1 {
                        "occurrence"
                    } else {
                        "occurrences"
                    };
                    Ok(JobSuccess {
                        note: Some(format!("Replaced {count} {noun} in the saved copy.")),
                    })
                })
            }
            tool @ (Tool::Protect | Tool::Unlock) => {
                self.job.validate_paths()?;
                ensure!(
                    !self.job.password.is_empty(),
                    "Enter the document password."
                );
                if tool == Tool::Protect {
                    ensure!(
                        !self.job.owner_password.is_empty(),
                        "Enter the owner password."
                    );
                    ensure!(
                        self.job.password != self.job.owner_password,
                        "Choose a different owner password."
                    );
                }
                let input = PathBuf::from(&self.job.inputs[0]);
                let output = PathBuf::from(&self.job.output);
                let password = Secret::take(&mut self.job.password);
                let owner = Secret::take(&mut self.job.owner_password);
                Box::new(move || {
                    let result = if tool == Tool::Protect {
                        the_clerk::security::protect(
                            &input,
                            &output,
                            password.value(),
                            owner.value(),
                        )
                    } else {
                        the_clerk::security::unlock(&input, &output, password.value())
                    };
                    result.map(|()| JobSuccess::default())
                })
            }
            Tool::Ocr => {
                self.job.validate_paths()?;
                let input = PathBuf::from(&self.job.inputs[0]);
                let output = PathBuf::from(&self.job.output);
                let options = the_clerk::ocr::OcrOptions {
                    languages: self.job.ocr_language.trim().to_owned(),
                    dpi: self.job.ocr_dpi,
                    deskew: self.job.ocr_deskew,
                };
                Box::new(move || {
                    let report = the_clerk::ocr::searchable_pdf(&input, &output, &options)?;
                    let mut note = format!(
                        "{} pages: {} newly searchable, {} already searchable.",
                        report.total_pages, report.recognized_pages, report.skipped_text_pages
                    );
                    if !report.pages_without_text.is_empty() {
                        let pages = report
                            .pages_without_text
                            .iter()
                            .take(8)
                            .map(usize::to_string)
                            .collect::<Vec<_>>()
                            .join(", ");
                        note.push_str(&format!(" No text found on: {pages}"));
                        if report.pages_without_text.len() > 8 {
                            note.push_str(&format!(
                                " and {} more",
                                report.pages_without_text.len() - 8
                            ));
                        }
                        note.push('.');
                    }
                    note.push_str(" Review the recognized text for accuracy.");
                    Ok(JobSuccess { note: Some(note) })
                })
            }
            Tool::Select => {
                let args = self.job.args()?;
                let source = PathBuf::from(&self.job.inputs[0]);
                let stamp = self.organizer.source_stamp(&source);
                Box::new(move || {
                    if let Some(stamp) = stamp {
                        stamp.verify(&source)?;
                    }
                    the_clerk::run(&args).map(|()| JobSuccess::default())
                })
            }
            _ => {
                let args = self.job.args()?;
                Box::new(move || the_clerk::run(&args).map(|()| JobSuccess::default()))
            }
        };
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        std::thread::Builder::new()
            .name("clerk-job".into())
            .spawn(move || {
                let _ = tx.send(run());
                wake.request_repaint();
            })
            .context("Could not start the file operation")?;
        if inline {
            self.edit_workspace.mark_inline_save_started();
        }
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
        self.edit_workspace
            .finish_inline_save(matches!(self.status, Some(Ok(_))));
        if self.close_when_done && matches!(self.status, Some(Ok(_))) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        self.close_when_done = false;
    }

    fn navigation(&mut self, ui: &mut Ui) {
        let home = self.surface == Surface::Home;
        ui.spacing_mut().item_spacing.y = 3.0;
        if home {
            if !gui_home::navigation(self, ui) || self.surface != Surface::Home {
                return;
            }
        } else {
            ui.horizontal(|ui| {
                let texture = self.logo.get_or_insert_with(|| {
                    let icon = clerk_icon();
                    ui.ctx().load_texture(
                        "The Clerk logo",
                        egui::ColorImage::from_rgba_unmultiplied(
                            [icon.width as usize, icon.height as usize],
                            &icon.rgba,
                        ),
                        egui::TextureOptions::LINEAR,
                    )
                });
                ui.image((texture.id(), vec2(32.0, 32.0)));
                ui.label(RichText::new("The Clerk").size(23.0).strong().color(INK));
            });
            ui.add_space(10.0);
            if ui
                .add(
                    Button::new("Home")
                        .min_size(vec2(ui.available_width(), 34.0))
                        .frame(false),
                )
                .clicked()
            {
                self.go_home();
                return;
            }
            self.recents.nav_button(ui);
            ui.add_space(7.0);
            ui.label(RichText::new("ALL TOOLS").size(11.0).strong().color(MUTED));
        }
        for (index, &(heading, tools)) in GROUPS.iter().enumerate() {
            ui.add_space(6.0);
            let current = !home && tools.contains(&self.job.tool);
            let mut expanded = match self.tool_rail {
                ToolRail::FollowTool => current,
                ToolRail::Open(group) => group == index,
                ToolRail::Closed => false,
            };
            let group = Button::new(
                RichText::new(heading)
                    .size(12.0)
                    .strong()
                    .color(if current { ACCENT } else { MUTED }),
            )
            .stroke(Stroke::NONE)
            .corner_radius(6)
            .min_size(vec2(ui.available_width(), 26.0))
            .shortcut_text(if expanded { "−" } else { "+" });
            if ui.add(group).clicked() {
                expanded = !expanded;
                self.tool_rail = if expanded {
                    ToolRail::Open(index)
                } else {
                    ToolRail::Closed
                };
            }
            if !expanded {
                continue;
            }
            ui.add_space(3.0);
            for &tool in tools {
                let active = !home && tool == self.job.tool;
                let ink = if active { ACCENT } else { INK };
                let mut button = Button::new(RichText::new(tool.details().0).size(14.0).color(ink))
                    .min_size(vec2(ui.available_width(), 29.0))
                    .corner_radius(6)
                    .stroke(Stroke::NONE);
                if active {
                    button = button.fill(SELECTED);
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
                    self.choose_tool(tool);
                    // The rail's explicit Find & Replace command always opens
                    // the form, even after resuming from direct editing.
                    if tool == Tool::Replace {
                        self.edit_workspace.leave_inline();
                    }
                }
            }
        }
    }

    fn input_list(&mut self, ui: &mut Ui) {
        let tool = self.job.tool;
        if self.job.inputs.is_empty() {
            let hovering = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());
            let fill = if hovering { SELECTED } else { HOVER };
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
                                if matches!(
                                    tool,
                                    Tool::FromOffice
                                        | Tool::FromHtml
                                        | Tool::ResizeImage
                                        | Tool::ConvertImage
                                        | Tool::CompressImage
                                        | Tool::RemoveBackground
                                        | Tool::ImagePreset
                                ) {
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
                            let prefix = if tool == Tool::Compare {
                                if index == 0 {
                                    "Before".to_owned()
                                } else {
                                    "After ".to_owned()
                                }
                            } else {
                                format!("{:02}", index + 1)
                            };
                            ui.label(RichText::new(prefix).color(MUTED).monospace());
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
                self.job.clear_passwords();
                self.organizer.reset();
            }
            self.status = None;
        } else if let Some((a, b)) = swap {
            self.job.inputs.swap(a, b);
            self.status = None;
        }
    }

    fn options(&mut self, ui: &mut Ui) {
        let job = &mut self.job;
        if job.tool == Tool::Ocr {
            ui.add_space(12.0);
            ui.label("OCR language");
            if ui
                .add(
                    TextEdit::singleline(&mut job.ocr_language)
                        .hint_text("eng")
                        .desired_width(145.0)
                        .margin(8),
                )
                .changed()
            {
                self.status = None;
            }
            ui.label(
                RichText::new("Use installed Tesseract codes, for example eng or eng+hin.")
                    .small()
                    .color(MUTED),
            );
            ui.horizontal(|ui| {
                ui.label("Minimum OCR resolution");
                if ui
                    .add(
                        egui::DragValue::new(&mut job.ocr_dpi)
                            .range(200..=600)
                            .suffix(" DPI"),
                    )
                    .changed()
                {
                    self.status = None;
                }
            });
            if ui
                .checkbox(&mut job.ocr_deskew, "Straighten tilted scans")
                .changed()
            {
                self.status = None;
            }
            ui.label(
                RichText::new(
                    "Straightening can rerender scanned pages. Proofread the recognized text.",
                )
                .small()
                .color(MUTED),
            );
        }
        if job.tool == Tool::ImagePreset {
            ui.add_space(12.0);
            ui.label("Upload limit");
            for preset in [SizePreset::Photo50, SizePreset::Image20] {
                if ui
                    .selectable_value(&mut job.size_preset, preset, preset.label())
                    .changed()
                {
                    if !job.output.is_empty() {
                        let path = Path::new(&job.output);
                        let stem = path
                            .file_stem()
                            .and_then(|part| part.to_str())
                            .unwrap_or("Image");
                        let stem = stem
                            .strip_suffix("-photo50")
                            .or_else(|| stem.strip_suffix("-image20"))
                            .unwrap_or(stem);
                        job.output = path
                            .with_file_name(format!(
                                "{stem}-{}.{}",
                                preset.argument(),
                                preset.extension()
                            ))
                            .to_string_lossy()
                            .into_owned();
                    }
                    self.status = None;
                }
            }
            let hint = match job.size_preset {
                SizePreset::Photo50 => {
                    "JPEG, at most 49,999 bytes. Transparent areas become white."
                }
                SizePreset::Image20 => "WebP, at most 19,999 bytes. Preserves transparency.",
            };
            ui.label(RichText::new(hint).small().color(MUTED));
        }
        if job.tool == Tool::ResizeImage {
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                for (label, pixels) in ["Width", "Height"].into_iter().zip(&mut job.pixels) {
                    ui.label(label);
                    if ui
                        .add(
                            egui::DragValue::new(pixels)
                                .range(1..=16_383)
                                .speed(2.0)
                                .suffix(" px"),
                        )
                        .changed()
                    {
                        self.status = None;
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label("Sizing");
                if ui
                    .selectable_value(&mut job.stretch_image, false, "Fit")
                    .changed()
                    | ui.selectable_value(&mut job.stretch_image, true, "Stretch")
                        .changed()
                {
                    self.status = None;
                }
            });
            let hint = if job.stretch_image {
                "Stretch uses the exact width and height and may distort the image."
            } else {
                "Fit keeps proportions, and can enlarge a smaller image."
            };
            ui.label(RichText::new(hint).small().color(MUTED));
        }
        if job.tool == Tool::CompressImage {
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.label("Maximum file size");
                if ui
                    .add(
                        egui::DragValue::new(&mut job.target_kb)
                            .range(0.001..=u32::MAX as f64)
                            .speed(1.0)
                            .max_decimals(3)
                            .suffix(" KB"),
                    )
                    .changed()
                {
                    self.status = None;
                }
            });
            if ui
                .checkbox(&mut job.compress_resize, "Allow smaller image dimensions")
                .changed()
            {
                self.status = None;
            }
            ui.label(
                RichText::new("1 KB = 1,000 bytes. Quality may change; check the saved copy.")
                    .small()
                    .color(MUTED),
            );
        }
        if matches!(
            job.tool,
            Tool::ResizeImage | Tool::ConvertImage | Tool::CompressImage
        ) {
            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                ui.label("Save format");
                for kind in ImageFileType::ALL {
                    if ui
                        .selectable_value(&mut job.image_type, kind, kind.name())
                        .changed()
                    {
                        if !job.output.is_empty() {
                            job.output = Path::new(&job.output)
                                .with_extension(kind.extension())
                                .to_string_lossy()
                                .into_owned();
                        }
                        self.status = None;
                    }
                }
            });
            let hint = match (job.tool, job.image_type) {
                (_, ImageFileType::Jpeg) => Some("JPEG turns transparent areas white."),
                (Tool::CompressImage, ImageFileType::Bmp) => {
                    Some("BMP is uncompressed. To fit a small limit, try JPEG or WebP.")
                }
                _ => None,
            };
            if let Some(hint) = hint {
                ui.label(RichText::new(hint).small().color(MUTED));
            }
        }
        if job.tool == Tool::RemoveBackground {
            ui.add_space(12.0);
            ui.label("Background color");
            if ui
                .add(
                    TextEdit::singleline(&mut job.background_color)
                        .hint_text("Automatic, or enter #RRGGBB")
                        .desired_width(f32::INFINITY)
                        .margin(8),
                )
                .changed()
            {
                self.status = None;
            }
            ui.horizontal(|ui| {
                ui.label("Tolerance");
                if ui
                    .add(egui::Slider::new(&mut job.background_tolerance, 0..=255))
                    .changed()
                {
                    self.status = None;
                }
            });
            ui.label(RichText::new("Higher tolerance removes more similar colors and may cut into the subject. Output is PNG.")
                .small().color(MUTED));
        }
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
        if job.tool == Tool::Crop {
            ui.add_space(12.0);
            ui.label("Trim from each edge");
            ui.columns(4, |columns| {
                for ((ui, name), margin) in columns
                    .iter_mut()
                    .zip(["Top", "Right", "Bottom", "Left"])
                    .zip(&mut job.margins)
                {
                    ui.label(RichText::new(name).small().color(MUTED));
                    if ui
                        .add(
                            egui::DragValue::new(margin)
                                .range(0.0..=f64::MAX)
                                .speed(0.25)
                                .max_decimals(2)
                                .suffix(" pt"),
                        )
                        .changed()
                    {
                        self.status = None;
                    }
                }
            });
            ui.label(
                RichText::new("72 points = 1 inch. Leave an edge at 0 to keep it.")
                    .small()
                    .color(MUTED),
            );
        }
        if job.tool == Tool::Number {
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.label("Start numbering at");
                if ui
                    .add(
                        egui::DragValue::new(&mut job.first_number)
                            .range(1..=u32::MAX)
                            .speed(1.0),
                    )
                    .changed()
                {
                    self.status = None;
                }
            });
            ui.label(
                RichText::new(
                    "Numbers follow the listed page order, or document order if left blank.",
                )
                .small()
                .color(MUTED),
            );
        }
        if job.tool == Tool::Watermark {
            ui.add_space(12.0);
            ui.label("Watermark text");
            if ui
                .add(
                    TextEdit::singleline(&mut job.watermark)
                        .hint_text("e.g. DRAFT")
                        .desired_width(f32::INFINITY)
                        .margin(8),
                )
                .changed()
            {
                self.status = None;
            }
            ui.label(
                RichText::new("Use up to 120 printable Western European characters.")
                    .small()
                    .color(MUTED),
            );
        }
        if job.tool == Tool::Replace {
            ui.add_space(12.0);
            for (label, hint, field) in [
                ("Find", "Exact text to find", &mut job.find_text),
                (
                    "Replace with",
                    "Leave blank to remove matches",
                    &mut job.replace_with,
                ),
            ] {
                ui.label(label);
                if ui
                    .add(
                        TextEdit::singleline(field)
                            .hint_text(hint)
                            .desired_width(f32::INFINITY)
                            .margin(8),
                    )
                    .changed()
                {
                    self.status = None;
                }
            }
            ui.label(
                RichText::new(
                    "Case and spaces must match exactly. The PDF's font must support the characters. This is not redaction.",
                )
                .small()
                .color(MUTED),
            );
        }
        if job.tool == Tool::Redact {
            ui.add_space(12.0);
            ui.label("Rectangle from the visible page's top-left corner");
            ui.columns(4, |columns| {
                for ((ui, name), measure) in columns
                    .iter_mut()
                    .zip(["Left", "Top", "Width", "Height"])
                    .zip(&mut job.redaction)
                {
                    ui.label(RichText::new(name).small().color(MUTED));
                    if ui
                        .add(
                            egui::DragValue::new(measure)
                                .range(0.0..=f64::MAX)
                                .speed(0.25)
                                .max_decimals(2)
                                .suffix(" pt"),
                        )
                        .changed()
                    {
                        self.status = None;
                    }
                }
            });
            ui.label(
                RichText::new(
                    "72 points = 1 inch. Requires Poppler. The original remains unchanged.",
                )
                .small()
                .color(MUTED),
            );
            ui.horizontal(|ui| {
                ui.label("Render resolution");
                if ui
                    .add(
                        egui::DragValue::new(&mut job.redact_dpi)
                            .range(72..=300)
                            .suffix(" DPI"),
                    )
                    .changed()
                {
                    self.status = None;
                }
            });
        }
        if matches!(job.tool, Tool::Protect | Tool::Unlock) {
            ui.add_space(12.0);
            let label = if job.tool == Tool::Protect {
                "Password to open the PDF"
            } else {
                "Current PDF password"
            };
            if masked_password(ui, label, &mut job.password) {
                self.status = None;
            }
            if job.tool == Tool::Protect {
                if masked_password(ui, "Owner password", &mut job.owner_password) {
                    self.status = None;
                }
                ui.label(RichText::new("Use a different owner password to control the document's security settings.")
                    .small().color(MUTED));
            }
        }
        if job.tool == Tool::Signature {
            ui.add_space(12.0);
            ui.label("Name to place on the PDF");
            if ui
                .add(
                    TextEdit::singleline(&mut job.signature)
                        .hint_text("Type a name")
                        .desired_width(f32::INFINITY)
                        .margin(8),
                )
                .changed()
            {
                self.status = None;
            }
            ui.label(
                RichText::new("Use up to 64 printable Western European characters.")
                    .small()
                    .color(MUTED),
            );
        }
        if job.tool.has_page_selection()
            && (job.tool != Tool::Select || job.inputs.is_empty() || self.organizer.manual())
        {
            ui.add_space(8.0);
            let hint = if job.tool == Tool::Select {
                "In the order to keep, e.g. 3,1,2"
            } else if job.tool == Tool::Signature {
                "Page 1 if left blank"
            } else {
                "All pages if left blank"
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
                RichText::new("Use comma-separated page numbers, e.g. 1,3,7.")
                    .small()
                    .color(MUTED),
            );
        }
    }

    fn workspace(&mut self, ui: &mut Ui) {
        if matches!(
            self.job.tool,
            Tool::FromJpg | Tool::FromOffice | Tool::FromHtml
        ) {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Create from").small().color(MUTED));
                for (tool, label) in [
                    (Tool::FromJpg, "Images"),
                    (Tool::FromOffice, "Office"),
                    (Tool::FromHtml, "HTML"),
                ] {
                    if ui.selectable_label(self.job.tool == tool, label).clicked()
                        && self.job.tool != tool
                    {
                        self.choose_tool(tool);
                    }
                }
            });
            ui.add_space(10.0);
        }

        let (name, _, help) = self.job.tool.details();
        ui.label(RichText::new(name).size(26.0).strong().color(INK));
        ui.label(RichText::new(help).size(14.0).color(MUTED));
        if let Some(notice) = &self.drop_notice {
            ui.label(RichText::new(notice).small().color(ACCENT));
        }
        ui.add_space(17.0);
        Frame::new()
            .fill(SHEET)
            .stroke(Stroke::new(1.0_f32, LINE))
            .inner_margin(20)
            .corner_radius(12)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let multiple = self.job.tool.multiple();
                    let source = if multiple {
                        if self.job.tool == Tool::Compare {
                            format!("PDF versions ({}/2)", self.job.inputs.len())
                        } else {
                            format!("Source files ({})", self.job.inputs.len())
                        }
                    } else {
                        "Source file".into()
                    };
                    ui.label(RichText::new(source).strong().size(16.0).color(INK));
                    if !self.job.inputs.is_empty()
                        && !(self.job.tool == Tool::Compare && self.job.inputs.len() == 2)
                    {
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
                if self.job.tool == Tool::Select {
                    if let Some(source) = self.job.inputs.first() {
                        if self
                            .organizer
                            .show(ui, Path::new(source), &mut self.job.pages)
                        {
                            self.status = None;
                        }
                    }
                }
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

    fn action_messages(&mut self, ui: &mut Ui) -> bool {
        if self.worker.is_some() {
            ui.horizontal_wrapped(|ui| {
                ui.spinner();
                ui.label("Processing on this computer…");
                if self.close_when_done && ui.button("Keep open when finished").clicked() {
                    self.close_when_done = false;
                }
            });
            return true;
        }
        if let Some(Err(error)) = &self.status {
            Frame::new()
                .fill(ERROR_FILL)
                .inner_margin(10)
                .corner_radius(6)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ScrollArea::vertical()
                        .id_salt("error")
                        .max_height(80.0)
                        .show(ui, |ui| {
                            let details = format!("{error:#}");
                            ui.colored_label(ERROR, format!("Could not continue: {details}"));
                            if let Some(help) = gui_prereqs::failure_help(&details) {
                                ui.label(RichText::new(help).small().color(MUTED));
                            }
                        });
                });
            ui.add_space(4.0);
        }
        if let Some(Ok(JobSuccess { note: Some(note) })) = &self.status {
            ui.label(RichText::new(note).small().color(MUTED));
            ui.add_space(4.0);
        }
        false
    }

    fn action_spec(&self) -> Option<(&'static str, Option<&'static str>)> {
        let job = &self.job;
        let action = match job.tool {
            Tool::Optimize => "Optimize PDF",
            Tool::Merge => "Merge PDFs",
            Tool::Select | Tool::Rotate => "Save new PDF",
            Tool::Crop => "Apply crop",
            Tool::Number => "Add numbers",
            Tool::Watermark => "Apply watermark",
            Tool::Replace => "Save edited copy",
            Tool::Compare => "Save report",
            Tool::Redact => "Redact copy",
            Tool::Protect => "Protect copy",
            Tool::Unlock => "Unlock copy",
            Tool::Signature => "Stamp signature",
            Tool::ResizeImage => "Resize copy",
            Tool::ConvertImage => "Convert image",
            Tool::CompressImage => "Compress copy",
            Tool::RemoveBackground => "Save PNG",
            Tool::Ocr => "Make searchable",
            Tool::ImagePreset => "Save under limit",
            Tool::Batch => return None,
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
            Some("Select or enter the pages to keep.")
        } else if job.tool == Tool::Crop && job.margins.iter().all(|margin| *margin == 0.0) {
            Some("Set a margin for at least one edge.")
        } else if job.tool == Tool::Watermark && job.watermark.trim().is_empty() {
            Some("Enter the watermark text.")
        } else if job.tool == Tool::Watermark && job.watermark.trim().chars().count() > 120 {
            Some("Keep the watermark to 120 characters.")
        } else if let (Tool::Replace, Some(issue)) = (
            job.tool,
            if self.edit_workspace.inline_selected() {
                self.edit_workspace.inline_issue()
            } else {
                job.replace_text_issue()
            },
        ) {
            Some(issue)
        } else if job.tool == Tool::Compare && job.inputs.len() != 2 {
            Some("Add both versions of the PDF.")
        } else if job.tool == Tool::Redact && (job.redaction[2] <= 0.0 || job.redaction[3] <= 0.0) {
            Some("Set the width and height of the area to redact.")
        } else if matches!(job.tool, Tool::Protect | Tool::Unlock) && job.password.is_empty() {
            Some("Enter the document password.")
        } else if job.tool == Tool::Protect && job.owner_password.is_empty() {
            Some("Enter the owner password.")
        } else if job.tool == Tool::Signature && job.signature.trim().is_empty() {
            Some("Enter the name to stamp.")
        } else if job.tool == Tool::Signature && job.signature.trim().chars().count() > 64 {
            Some("Keep the name to 64 characters.")
        } else if job.tool == Tool::Ocr && job.ocr_language.trim().is_empty() {
            Some("Enter an installed OCR language code.")
        } else if job.output.trim().is_empty() {
            Some("Choose a destination.")
        } else {
            None
        };
        Some((action, missing))
    }

    fn action_shortcut() -> &'static str {
        if cfg!(target_os = "macos") {
            "Cmd+Enter"
        } else {
            "Ctrl+Enter"
        }
    }

    fn saved_action_info(&self, ui: &mut Ui) {
        ui.label(RichText::new("Saved").strong().color(ACCENT));
        if ui
            .button("Copy path")
            .on_hover_text(&self.job.output)
            .clicked()
        {
            ui.ctx().copy_text(self.job.output.clone());
        }
    }

    fn submit_action(&mut self, ui: &Ui, submit: bool, missing: Option<&str>) {
        if submit && ui.is_enabled() {
            self.status = if let Some(issue) = missing {
                Some(Err(anyhow::anyhow!("{issue}")))
            } else {
                self.start(ui.ctx()).err().map(Err)
            };
        }
    }

    // The document editor places this single real action in its ribbon.
    fn editor_primary_action(&mut self, ui: &mut Ui, run_key: bool) {
        let Some((label, missing)) = self.action_spec() else {
            return;
        };
        let busy = self.worker.is_some();
        let enabled = !busy && missing.is_none();
        let response = ui
            .scope(|ui| {
                let widgets = &mut ui.visuals_mut().widgets;
                widgets.inactive.weak_bg_fill = if enabled { ACCENT } else { DISABLED };
                widgets.hovered.weak_bg_fill = FOREST_HOVER;
                widgets.active.weak_bg_fill = FOREST_ACTIVE;
                let color = if enabled { Color32::WHITE } else { INK };
                ui.add_enabled(
                    enabled,
                    Button::new(RichText::new(label).strong().color(color))
                        .min_size(vec2(0.0, 32.0))
                        .stroke(Stroke::NONE)
                        .corner_radius(6),
                )
            })
            .inner
            .on_hover_text(Self::action_shortcut())
            .on_disabled_hover_text(if busy {
                "Wait for the current operation to finish."
            } else {
                missing.unwrap_or_default()
            });
        if response.has_focus() {
            ui.painter().rect_stroke(
                response.rect.expand(2.0),
                8,
                Stroke::new(1.5_f32, ACCENT),
                egui::StrokeKind::Outside,
            );
        }
        self.submit_action(ui, !busy && (response.clicked() || run_key), missing);
    }

    fn editor_action_status(&mut self, ui: &mut Ui) {
        if !self.action_messages(ui) && matches!(self.status, Some(Ok(_))) {
            ui.horizontal_wrapped(|ui| self.saved_action_info(ui));
        }
    }

    // Keep the action, any error and its remedy visible even when a long
    // source list or a small window requires scrolling a standalone tool.
    fn actions(&mut self, ui: &mut Ui, run_key: bool) {
        if self.action_messages(ui) {
            return;
        }
        let Some((action, missing)) = self.action_spec() else {
            return;
        };
        let mut submit = run_key;
        ui.horizontal(|ui| {
            let available = (ui.available_width() - 152.0).max(60.0);
            ui.allocate_ui_with_layout(
                vec2(available, 38.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    if matches!(self.status, Some(Ok(_))) {
                        self.saved_action_info(ui);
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
                submit |= primary(ui, action, missing.is_none())
                    .on_hover_text(Self::action_shortcut())
                    .clicked();
            });
        });
        self.submit_action(ui, submit, missing);
    }

    fn show(&mut self, ctx: &egui::Context) {
        self.poll(ctx);
        self.batch.poll_events();
        let idle = self.worker.is_none() && !self.batch.is_running();
        let recent = self.recents.poll(idle);
        let reopened = recent.is_some();
        if let Some(path) = recent {
            self.reopen_recent(path);
        }
        if self.batch.is_running() && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.batch.request_cancel();
            self.batch_close = true;
        }
        let mut run_key = false;
        let began_on_home = self.surface == Surface::Home;
        if idle {
            let files = ctx.input(|i| i.raw.dropped_files.clone());
            if !files.is_empty() {
                if let Some(paths) = files
                    .into_iter()
                    .map(|f| f.path)
                    .collect::<Option<Vec<_>>>()
                {
                    self.drop_files(paths);
                } else {
                    self.status = Some(Err(anyhow::anyhow!(
                        "Drop local files or use the file picker."
                    )));
                }
            }
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::O)) {
                if self.edit_workspace.has_pending_inline_edit() {
                    self.status = Some(Err(anyhow::anyhow!(
                        "Save or discard the current text edit before opening another file."
                    )));
                } else if self.surface == Surface::Home
                    || gui_edit_workspace::supports(self.job.tool)
                {
                    self.pick_pdf_to_edit();
                } else {
                    self.browse();
                }
            }
            let requested =
                ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter));
            run_key = !began_on_home
                && !reopened
                && self.surface == Surface::Workspace
                && self.job.tool != Tool::Batch
                && !self.edit_workspace.viewing()
                && requested;
        }
        let uses_editor =
            self.surface == Surface::Workspace && gui_edit_workspace::supports(self.job.tool);
        if !uses_editor {
            let home_navigation = self.surface == Surface::Home;
            let rail_width = if home_navigation {
                (ctx.screen_rect().width() * 0.145).clamp(156.0, 244.0)
            } else {
                190.0
            };
            egui::SidePanel::left("tools")
                .exact_width(rail_width)
                .resizable(false)
                .frame(
                    Frame::new()
                        .fill(if home_navigation {
                            gui_theme::IVORY
                        } else {
                            SHEET
                        })
                        .stroke(Stroke::new(1.0_f32, LINE))
                        .inner_margin(egui::Margin::symmetric(13, 17)),
                )
                .show(ctx, |ui| {
                    ScrollArea::vertical()
                        .id_salt("navigation")
                        .show(ui, |ui| ui.add_enabled_ui(idle, |ui| self.navigation(ui)));
                });
        }
        if self.surface == Surface::Workspace
            && !uses_editor
            && self.job.tool != Tool::Batch
            && !self.edit_workspace.viewing()
        {
            egui::TopBottomPanel::bottom("actions")
                .min_height(68.0)
                .resizable(false)
                .frame(
                    Frame::new()
                        .fill(SHEET)
                        .inner_margin(egui::Margin::symmetric(28, 14)),
                )
                .show(ctx, |ui| {
                    ui.add_enabled_ui(!reopened, |ui| self.actions(ui, run_key));
                });
        }
        let outer_margin = if uses_editor {
            egui::Margin::ZERO
        } else if self.surface == Surface::Home {
            egui::Margin::symmetric(20, 19)
        } else {
            egui::Margin::symmetric(28, 24)
        };
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(if self.surface == Surface::Home {
                        gui_theme::IVORY
                    } else {
                        CANVAS
                    })
                    .inner_margin(outer_margin),
            )
            .show(ctx, |ui| {
                if self.surface == Surface::Home {
                    ScrollArea::vertical()
                        .id_salt("home-dashboard")
                        .show(ui, |ui| gui_home::show(self, ui, idle));
                } else if gui_edit_workspace::supports(self.job.tool) {
                    gui_edit_workspace::show(self, ui, run_key);
                } else {
                    ScrollArea::vertical().id_salt("workspace").show(ui, |ui| {
                        if self.job.tool == Tool::Batch {
                            if let Some(notice) = &self.drop_notice {
                                ui.label(RichText::new(notice).small().color(ACCENT));
                            }
                            self.batch.show(ui, ctx);
                        } else {
                            ui.add_enabled_ui(self.worker.is_none(), |ui| self.workspace(ui));
                        }
                    });
                }
            });
        self.recents.show(ctx, idle);
        if self.batch_close && !self.batch.is_running() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            self.batch_close = false;
        }
        if ctx.input(|i| !i.raw.hovered_files.is_empty()) {
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("clerk-drop"),
            ));
            let viewport = ctx.screen_rect();
            painter.rect_stroke(
                viewport.shrink(2.0),
                6,
                Stroke::new(2.0_f32, ACCENT),
                egui::StrokeKind::Inside,
            );
            let text = if idle {
                "Drop files anywhere to open a tool"
            } else {
                "Wait for the current job to finish"
            };
            let text = painter.layout_no_wrap(
                text.to_owned(),
                egui::FontId::proportional(15.0),
                Color32::WHITE,
            );
            let banner = egui::Rect::from_center_size(
                viewport.center_top() + vec2(0.0, 28.0),
                text.size() + vec2(32.0, 16.0),
            );
            painter.rect_filled(banner, 7, ACCENT);
            painter.galley(banner.center() - text.size() * 0.5, text, Color32::WHITE);
        }
    }
}

fn route_drop(current: Tool, files: &[PathBuf]) -> Result<Tool> {
    ensure!(!files.is_empty(), "Drop at least one file.");
    if current == Tool::Batch {
        return Ok(current);
    }
    let recognized = |path: &Path| {
        [
            Tool::Optimize,
            Tool::ResizeImage,
            Tool::FromOffice,
            Tool::FromHtml,
        ]
        .into_iter()
        .any(|tool| tool.accepts(path))
    };
    ensure!(
        files.iter().all(|path| path.is_dir() || recognized(path)),
        "Use PDF, a supported image, DOCX, PPTX, XLSX or HTML files."
    );
    if files.iter().any(|path| path.is_dir()) {
        return Ok(Tool::Batch);
    }
    let keep = (files.len() == 1 || current.multiple())
        && (current != Tool::Compare || files.len() <= 2)
        && files.iter().all(|path| current.accepts(path));
    if keep {
        return Ok(current);
    }
    if files.len() > 1 {
        if files.iter().all(|path| Tool::Merge.accepts(path)) {
            return Ok(Tool::Merge);
        }
        if files.iter().all(|path| Tool::FromJpg.accepts(path)) {
            return Ok(Tool::FromJpg);
        }
        return Ok(Tool::Batch);
    }
    [
        Tool::Optimize,
        Tool::ResizeImage,
        Tool::FromOffice,
        Tool::FromHtml,
    ]
    .into_iter()
    .find(|tool| tool.accepts(&files[0]))
    .context("No matching tool for that file.")
}

fn open_shortcut() -> &'static str {
    if cfg!(target_os = "macos") {
        "Cmd+O"
    } else {
        "Ctrl+O"
    }
}

fn masked_password(ui: &mut Ui, label: &str, value: &mut String) -> bool {
    ui.label(label);
    let mut output = TextEdit::singleline(value)
        .password(true)
        .desired_width(f32::INFINITY)
        .margin(8)
        .show(ui);
    // Never keep an undo history of plaintext entered in a password box.
    output.state.clear_undoer();
    output.response.changed()
}

fn primary(ui: &mut Ui, label: &str, enabled: bool) -> egui::Response {
    ui.scope(|ui| {
        let widgets = &mut ui.visuals_mut().widgets;
        widgets.inactive.weak_bg_fill = if enabled { ACCENT } else { DISABLED };
        widgets.hovered.weak_bg_fill = FOREST_HOVER;
        widgets.active.weak_bg_fill = FOREST_ACTIVE;
        let color = if enabled { Color32::WHITE } else { INK };
        let label = RichText::new(label).strong().color(color);
        let response = ui
            .add_enabled_ui(enabled, |ui| {
                ui.add_sized(
                    vec2(138.0, 38.0),
                    Button::new(label).stroke(Stroke::NONE).corner_radius(6),
                )
            })
            .inner;
        if response.has_focus() {
            ui.painter().rect_stroke(
                response.rect.expand(2.0),
                8,
                Stroke::new(1.5_f32, ACCENT),
                egui::StrokeKind::Outside,
            );
        }
        response
    })
    .inner
}

impl eframe::App for Clerk {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.show(ctx);
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1000.0, 640.0])
            .with_min_inner_size([720.0, 520.0])
            .with_icon(clerk_icon().clone())
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        "The Clerk",
        options,
        Box::new(|cc| {
            configure(&cc.egui_ctx);
            Ok(Box::new(Clerk {
                recents: gui_recent::RecentFiles::start(&cc.egui_ctx),
                ..Clerk::default()
            }))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Modifiers, RawInput};

    #[test]
    fn home_edit_remains_visible_and_cancel_keeps_dashboard() {
        let ctx = egui::Context::default();
        configure(&ctx);
        let mut app = Clerk::default();
        let layout = ctx.run(
            RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(720.0, 520.0),
                )),
                ..Default::default()
            },
            |ctx| app.show(ctx),
        );
        let label_positions = |label: &str| {
            layout
                .shapes
                .iter()
                .filter_map(move |shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text() == label => {
                        Some(text.visual_bounding_rect().center())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let opener = label_positions("Open PDF");
        assert_eq!(opener.len(), 1, "Home must expose one primary opener");
        let recent = label_positions("Recent files");
        assert_eq!(recent.len(), 1);
        assert!(opener[0].y < recent[0].y);
        for action in ["Edit PDF", "Create PDF", "Combine PDFs", "Compress PDF"] {
            assert!(
                label_positions(action).iter().any(|p| p.y < recent[0].y),
                "{action} missing above history"
            );
        }
        assert!(opener[0].x < 720.0 && opener[0].y < 520.0);
        let cancelled = ctx.run(click(&layout, "Open PDF"), |ctx| app.show(ctx));
        assert!(app.surface == Surface::Home);
        assert!(app.job.inputs.is_empty());
        assert!(app.worker.is_none());
        assert!(cancelled.shapes.iter().any(|shape| matches!(
            &shape.shape, egui::Shape::Text(text) if text.galley.text() == "Recent files"
        )));
        let _ = ctx.run(
            RawInput {
                dropped_files: vec![egui::DroppedFile {
                    path: Some("report.pdf".into()),
                    ..Default::default()
                }],
                ..Default::default()
            },
            |ctx| app.show(ctx),
        );
        assert!(app.surface == Surface::Workspace && app.job.tool == Tool::Replace);
        assert_eq!(app.job.inputs, ["report.pdf"]);
        assert!(app.worker.is_none());
    }

    #[test]
    fn recent_file_loads_a_compatible_tool_and_does_not_run() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("letter.pdf");
        let dest = dir.path().join("letter-optimized.pdf");
        std::fs::write(&source, "original")?;
        std::fs::write(&dest, "existing output")?;
        let mut app = Clerk::default();
        app.choose_tool(Tool::ResizeImage);
        app.reopen_recent(source.clone());
        assert!(app.job.tool == Tool::Optimize);
        assert_eq!(app.job.inputs, [source.to_string_lossy().into_owned()]);
        assert!(app.worker.is_none());
        assert_eq!(std::fs::read(source)?, b"original");
        assert_eq!(std::fs::read(dest)?, b"existing output");
        Ok(())
    }

    #[test]
    fn drops_choose_compatible_tools_and_leave_jobs_unstarted() -> Result<()> {
        let mut app = Clerk::default();
        let ctx = egui::Context::default();
        configure(&ctx);
        let _ = ctx.run(
            RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(900.0, 660.0),
                )),
                dropped_files: vec![egui::DroppedFile {
                    path: Some("studio.webp".into()),
                    ..Default::default()
                }],
                ..Default::default()
            },
            |ctx| app.show(ctx),
        );
        assert!(app.job.tool == Tool::ResizeImage);
        assert_eq!(app.job.inputs, ["studio.webp"]);
        assert!(app.worker.is_none());
        assert!(app
            .drop_notice
            .as_deref()
            .is_some_and(|text| text.contains("Resize image")));
        assert!(route_drop(Tool::Compare, &["A.pdf".into(), "B.pdf".into()])? == Tool::Compare);
        assert!(route_drop(Tool::Optimize, &["A.pdf".into(), "B.pdf".into()])? == Tool::Merge);
        assert!(route_drop(Tool::Ocr, &["scan.pdf".into()])? == Tool::Ocr);
        assert!(route_drop(Tool::Optimize, &["A.pdf".into(), "B.png".into()])? == Tool::Batch);
        assert!(route_drop(Tool::Optimize, &["notes.txt".into()]).is_err());
        Ok(())
    }

    #[test]
    fn presets_and_ocr_have_the_expected_option_order() -> Result<()> {
        let mut job = Job::default();
        job.switch(Tool::ImagePreset);
        job.add(vec!["Source.png".into()])?;
        assert_eq!(
            job.args()?,
            [
                "image-preset",
                "Source.png",
                "Source-photo50.jpg",
                "photo50"
            ]
        );
        job.size_preset = SizePreset::Image20;
        job.refresh_output();
        assert_eq!(
            job.args()?,
            [
                "image-preset",
                "Source.png",
                "Source-image20.webp",
                "image20"
            ]
        );
        job.switch(Tool::Ocr);
        job.add(vec!["Scan.pdf".into()])?;
        job.ocr_deskew = true;
        assert_eq!(
            job.args()?,
            [
                "ocr",
                "Scan.pdf",
                "Scan-searchable.pdf",
                "eng",
                "300",
                "deskew"
            ]
        );
        Ok(())
    }

    #[test]
    fn ocr_worker_reports_existing_searchable_pages() -> Result<()> {
        for binary in ["pdfinfo", "pdftotext"] {
            if std::process::Command::new(binary)
                .arg("-v")
                .output()
                .is_err()
            {
                eprintln!("Skipping OCR worker test: {binary} unavailable.");
                return Ok(());
            }
        }
        let dir = tempfile::tempdir()?;
        let html = dir.path().join("sample.html");
        let source = dir.path().join("sample.pdf");
        std::fs::write(&html, "<p>This page is already searchable.</p>")?;
        the_clerk::html::html_to_pdf(&html, &source)?;
        let original = std::fs::read(&source)?;
        let mut app = Clerk::default();
        app.choose_tool(Tool::Ocr);
        app.job.add(vec![source.clone()])?;
        app.start(&egui::Context::default())?;
        let result = app
            .worker
            .take()
            .context("OCR worker was not queued")?
            .recv_timeout(Duration::from_secs(15))??;
        assert!(result
            .note
            .is_some_and(|note| note.contains("0 newly searchable, 1 already searchable")));
        assert_eq!(std::fs::read(&source)?, original);
        assert_eq!(
            std::fs::read(dir.path().join("sample-searchable.pdf"))?,
            original
        );
        Ok(())
    }

    #[test]
    fn image_formats_and_options_reach_the_cli() {
        let mut job = Job::default();
        job.switch(Tool::ResizeImage);
        job.add(vec!["Sample Photo.JPEG".into()]).unwrap();
        job.pixels = [640, 480];
        assert_eq!(
            job.args().unwrap(),
            [
                "resize-image",
                "Sample Photo.JPEG",
                "Sample Photo-resized.jpg",
                "640",
                "480",
                "fit"
            ]
        );
        job.stretch_image = true;
        assert_eq!(job.args().unwrap().last().unwrap(), "stretch");
        job.image_type = ImageFileType::Webp;
        job.switch(Tool::ConvertImage);
        assert_eq!(
            job.args().unwrap(),
            [
                "convert-image",
                "Sample Photo.JPEG",
                "Sample Photo-converted.webp",
                "webp"
            ]
        );
        job.switch(Tool::CompressImage);
        job.target_kb = 42.125;
        job.compress_resize = true;
        assert_eq!(
            job.args().unwrap(),
            [
                "compress-image",
                "Sample Photo.JPEG",
                "Sample Photo-compressed.jpg",
                "42.125",
                "resize"
            ]
        );
        job.switch(Tool::RemoveBackground);
        job.background_color = "#F2EFE9".into();
        assert_eq!(
            job.args().unwrap(),
            [
                "remove-background",
                "Sample Photo.JPEG",
                "Sample Photo-transparent.png",
                "28",
                "#F2EFE9"
            ]
        );
        job.background_color = "#red".into();
        assert!(job.args().is_err());
    }

    #[test]
    fn image_tools_resize_jpeg_to_png_in_the_desktop() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("landscape.jpg");
        image::RgbImage::from_pixel(32, 24, image::Rgb([22, 44, 66])).save(&source)?;
        let original = std::fs::read(&source)?;
        let ctx = egui::Context::default();
        configure(&ctx);
        let mut app = Clerk::default();
        let first = ctx.run(
            RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(900.0, 660.0),
                )),
                ..Default::default()
            },
            |ctx| app.show(ctx),
        );
        let _ = ctx.run(click(&first, "All tools"), |ctx| app.show(ctx));
        let all_tools = ctx.run(RawInput::default(), |ctx| app.show(ctx));
        let _ = ctx.run(click(&all_tools, "IMAGE TOOLS"), |ctx| app.show(ctx));
        let tools = ctx.run(RawInput::default(), |ctx| app.show(ctx));
        let _ = ctx.run(click(&tools, "Resize image"), |ctx| app.show(ctx));
        assert!(app.job.tool == Tool::ResizeImage);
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
        app.job.pixels = [16, 16];
        let _ = ctx.run(click(&selected, "PNG"), |ctx| app.show(ctx));
        let resized = ctx.run(RawInput::default(), |ctx| app.show(ctx));
        let _ = ctx.run(click(&resized, "Resize copy"), |ctx| app.show(ctx));
        let receiver = app.worker.take().context("button did not start a job")?;
        receiver.recv_timeout(Duration::from_secs(15))??;
        let outcome = image::ImageReader::open(dir.path().join("landscape-resized.png"))?
            .with_guessed_format()?;
        assert_eq!(outcome.format(), Some(image::ImageFormat::Png));
        assert_eq!(outcome.into_dimensions()?, (16, 12));
        assert_eq!(std::fs::read(&source)?, original);
        Ok(())
    }

    #[test]
    fn image_worker_preserves_formats_enforces_size_and_clears_the_border() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("two-colors.bmp");
        image::RgbImage::from_fn(128, 128, |x, y| {
            if x < 20 || y < 20 || x >= 108 || y >= 108 {
                image::Rgb([245, 241, 232])
            } else {
                image::Rgb([(x * 7 + y * 3) as u8, (x * y) as u8, (x + y * 5) as u8])
            }
        })
        .save(&source)?;
        let original = std::fs::read(&source)?;
        let ctx = egui::Context::default();
        let mut app = Clerk::default();
        app.job.switch(Tool::CompressImage);
        app.job.add(vec![source.clone()])?;
        app.job.image_type = ImageFileType::Jpeg;
        let compressed = dir.path().join("compact.jpg");
        app.job.output = compressed.to_string_lossy().into_owned();
        app.job.target_kb = 2.5;
        app.job.compress_resize = true;
        app.start(&ctx)?;
        app.worker
            .take()
            .context("compression did not start")?
            .recv_timeout(Duration::from_secs(15))??;
        assert!(std::fs::metadata(&compressed)?.len() <= 2_500);
        assert_eq!(
            image::ImageReader::open(compressed)?
                .with_guessed_format()?
                .format(),
            Some(image::ImageFormat::Jpeg)
        );

        app.job.switch(Tool::ConvertImage);
        app.job.image_type = ImageFileType::Png;
        let converted = dir.path().join("converted.png");
        app.job.output = converted.to_string_lossy().into_owned();
        app.start(&ctx)?;
        app.worker
            .take()
            .context("conversion did not start")?
            .recv_timeout(Duration::from_secs(15))??;
        assert_eq!(
            image::open(&converted)?.to_rgb8().get_pixel(0, 0),
            &image::Rgb([245, 241, 232])
        );

        app.job.switch(Tool::RemoveBackground);
        app.job.add(vec![converted])?;
        app.start(&ctx)?;
        app.worker
            .take()
            .context("background removal did not start")?
            .recv_timeout(Duration::from_secs(15))??;
        let transparent = image::open(dir.path().join("converted-transparent.png"))?.to_rgba8();
        assert_eq!(transparent.get_pixel(0, 0).0[3], 0);
        assert_eq!(transparent.get_pixel(64, 64).0[3], 255);
        assert_eq!(std::fs::read(source)?, original);
        Ok(())
    }

    #[test]
    fn advanced_tool_settings_match_the_cli() {
        let mut job = Job::default();
        job.add(vec!["Source.pdf".into()]).unwrap();
        job.switch(Tool::Crop);
        assert!(job.args().is_err());
        job.margins = [12.5, 24.0, 0.0, 7.0];
        job.pages = "1,3".into();
        assert_eq!(
            job.args().unwrap(),
            [
                "crop",
                "Source.pdf",
                "Source-cropped.pdf",
                "12.5",
                "24",
                "0",
                "7",
                "1,3"
            ]
        );
        job.switch(Tool::Number);
        job.first_number = 17;
        assert_eq!(
            job.args().unwrap(),
            ["number-pages", "Source.pdf", "Source-numbered.pdf", "17"]
        );
        job.switch(Tool::Watermark);
        job.watermark = "Draft & review".into();
        assert_eq!(
            job.args().unwrap(),
            [
                "watermark",
                "Source.pdf",
                "Source-watermarked.pdf",
                "Draft & review"
            ]
        );
        job.switch(Tool::Replace);
        job.find_text = " literal  text ".into();
        job.pages = "2".into();
        assert_eq!(
            job.args().unwrap(),
            [
                "replace-text",
                "Source.pdf",
                "Source-edited.pdf",
                " literal  text ",
                "",
                "2"
            ]
        );
        assert!(job.args().is_ok());
        job.find_text = "line break\n".into();
        assert!(job.args().is_err());
        job.switch(Tool::Compare);
        assert!(job.args().is_err());
        job.add(vec!["Revision.pdf".into()]).unwrap();
        assert_eq!(
            job.args().unwrap(),
            [
                "compare",
                "Source.pdf",
                "Revision.pdf",
                "Source-comparison.html"
            ]
        );
        assert!(job.add(vec!["Extra.pdf".into()]).is_err());
        job.switch(Tool::Redact);
        job.redaction = [10.0, 20.0, 30.0, 40.0];
        assert_eq!(
            job.args().unwrap(),
            [
                "redact",
                "Source.pdf",
                "Source-redacted.pdf",
                "10",
                "20",
                "30",
                "40",
                "144"
            ]
        );
        job.switch(Tool::Signature);
        job.signature = "Test Person".into();
        assert_eq!(
            job.args().unwrap(),
            [
                "stamp-signature",
                "Source.pdf",
                "Source-signature.pdf",
                "Test Person",
                "1"
            ]
        );
        job.pages = "2,3".into();
        assert_eq!(job.args().unwrap().last().unwrap(), "2,3");
    }

    #[test]
    fn passwords_are_never_cli_arguments_or_plaintext_labels() {
        let mut app = Clerk::default();
        app.choose_tool(Tool::Protect);
        app.job.add(vec!["Source.pdf".into()]).unwrap();
        app.job.password = "test-open-password-a".into();
        app.job.owner_password = "test-owner-password-b".into();
        assert!(app.job.args().is_err());
        let ctx = egui::Context::default();
        configure(&ctx);
        let output = ctx.run(
            RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(900.0, 660.0),
                )),
                ..Default::default()
            },
            |ctx| app.show(ctx),
        );
        for shape in output.shapes {
            if let egui::Shape::Text(text) = &shape.shape {
                assert!(!text.galley.text().contains("test-open-password-a"));
                assert!(!text.galley.text().contains("test-owner-password-b"));
            }
        }
        app.choose_tool(Tool::Unlock);
        assert!(app.job.password.is_empty() && app.job.owner_password.is_empty());
    }

    #[test]
    fn desktop_protects_and_unlocks_via_private_worker() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let html = dir.path().join("test.html");
        let source = dir.path().join("test.pdf");
        std::fs::write(&html, "<p>Security round trip</p>")?;
        the_clerk::html::html_to_pdf(&html, &source)?;
        let original = std::fs::read(&source)?;
        let mut app = Clerk::default();
        let ctx = egui::Context::default();
        app.choose_tool(Tool::Protect);
        app.job.add(vec![source.clone()])?;
        app.job.password = "test-open-password-a".into();
        app.job.owner_password = "test-owner-password-b".into();
        app.start(&ctx)?;
        assert!(app.job.password.is_empty() && app.job.owner_password.is_empty());
        app.worker
            .take()
            .context("worker was not queued")?
            .recv_timeout(Duration::from_secs(15))??;
        let locked = dir.path().join("test-protected.pdf");
        assert!(lopdf_sec::Document::load(&locked)?.is_encrypted());
        app.choose_tool(Tool::Unlock);
        app.job.add(vec![locked])?;
        app.job.password = "test-owner-password-b".into();
        app.start(&ctx)?;
        assert!(app.job.password.is_empty());
        app.worker
            .take()
            .context("worker was not queued")?
            .recv_timeout(Duration::from_secs(15))??;
        let unlocked = lopdf_sec::Document::load(dir.path().join("test-protected-unlocked.pdf"))?;
        assert!(!unlocked.is_encrypted());
        assert_eq!(unlocked.get_pages().len(), 1);
        assert_eq!(std::fs::read(source)?, original);
        Ok(())
    }

    #[test]
    fn ribbon_shortcut_applies_the_same_missing_field_guard_as_the_button() {
        let ctx = egui::Context::default();
        configure(&ctx);
        let mut app = Clerk::default();
        app.choose_tool(Tool::Replace);
        app.edit_workspace.leave_inline();
        app.job.inputs.push("source.pdf".into());
        app.job.output = "edited.pdf".into();
        assert_eq!(
            app.action_spec(),
            Some(("Save edited copy", Some("Enter the text to find.")))
        );
        let layout = ctx.run(RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                app.editor_primary_action(ui, true);
                app.editor_action_status(ui);
            });
        });
        assert!(app.worker.is_none());
        assert_eq!(
            app.status
                .as_ref()
                .and_then(|status| status.as_ref().err())
                .map(ToString::to_string)
                .as_deref(),
            Some("Enter the text to find.")
        );
        assert!(layout.shapes.iter().any(|shape| matches!(
            &shape.shape, egui::Shape::Text(text)
                if text.galley.text() == "Could not continue: Enter the text to find."
        )));
    }

    #[test]
    fn desktop_finds_and_replaces_real_pdf_text() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let html = dir.path().join("text.html");
        let source = dir.path().join("text.pdf");
        std::fs::write(&html, "<p>First DRAFT page.</p>")?;
        the_clerk::html::html_to_pdf(&html, &source)?;
        let original = std::fs::read(&source)?;
        let ctx = egui::Context::default();
        configure(&ctx);
        let mut app = Clerk {
            test_pdf_selection: Some(source.clone()),
            ..Default::default()
        };
        let layout = ctx.run(
            RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(900.0, 660.0),
                )),
                ..Default::default()
            },
            |ctx| app.show(ctx),
        );
        let _ = ctx.run(click(&layout, "Open PDF"), |ctx| app.show(ctx));
        assert!(app.job.tool == Tool::Replace);
        assert!(app.surface == Surface::Workspace);
        assert_eq!(app.job.inputs, [source.to_string_lossy().into_owned()]);
        assert!(app.edit_workspace.inline_selected());
        // Keep the older Find & Replace path covered separately from direct editing.
        app.edit_workspace.leave_inline();
        app.job.find_text = "DRAFT".into();
        app.job.replace_with = "FINAL".into();
        let layout = ctx.run(RawInput::default(), |ctx| app.show(ctx));
        let save_actions = layout.shapes.iter().filter(|shape| matches!(
            &shape.shape, egui::Shape::Text(text) if text.galley.text() == "Save edited copy"
        )).count();
        assert_eq!(
            save_actions, 1,
            "editor must expose one primary save button"
        );
        let _ = ctx.run(click(&layout, "Save edited copy"), |ctx| app.show(ctx));
        let receiver = app.worker.take().context("button did not start a job")?;
        let result = receiver.recv_timeout(Duration::from_secs(15))??;
        assert_eq!(
            result.note.as_deref(),
            Some("Replaced 1 occurrence in the saved copy.")
        );
        let modified =
            lopdf::Document::load(dir.path().join("text-edited.pdf"))?.extract_text(&[1])?;
        assert!(
            modified.contains("First FINAL page.") && !modified.contains("DRAFT"),
            "{modified:?}"
        );
        assert_eq!(std::fs::read(&source)?, original);
        Ok(())
    }

    #[test]
    fn find_replace_form_preserves_unicode_case_and_whitespace() -> Result<()> {
        let mut app = Clerk::default();
        app.choose_tool(Tool::Replace);
        app.job.add(vec!["Source.pdf".into()])?;
        let ctx = egui::Context::default();
        configure(&ctx);
        let layout = ctx.run(
            RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(900.0, 660.0),
                )),
                ..Default::default()
            },
            |ctx| app.show(ctx),
        );
        let _ = ctx.run(click(&layout, "Exact text to find"), |ctx| app.show(ctx));
        let layout = ctx.run(
            RawInput {
                events: vec![Event::Text(" café α ".into())],
                ..Default::default()
            },
            |ctx| app.show(ctx),
        );
        let _ = ctx.run(click(&layout, "Leave blank to remove matches"), |ctx| {
            app.show(ctx)
        });
        let _ = ctx.run(
            RawInput {
                events: vec![Event::Text(" été Ω ".into())],
                ..Default::default()
            },
            |ctx| app.show(ctx),
        );
        assert_eq!(
            app.job.args()?,
            [
                "replace-text",
                "Source.pdf",
                "Source-edited.pdf",
                " café α ",
                " été Ω "
            ]
        );
        app.job.find_text = "é".repeat(256);
        assert!(app.job.args().is_ok());
        app.job.find_text.push('é');
        assert!(app.job.args().is_err());
        app.job.find_text = "abc\u{0085}".into();
        assert!(app.job.args().is_err());
        Ok(())
    }

    #[test]
    fn window_icon_renders_the_bundled_logo() {
        let icon = clerk_icon();
        assert_eq!((icon.width, icon.height), (256, 256));
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
        let (pixels, remaining) = icon.rgba.as_chunks::<4>();
        assert!(remaining.is_empty());
        for corner in [0, 255, 255 * 256, 256 * 256 - 1] {
            assert_eq!(pixels[corner][3], 0);
        }
        assert!(pixels
            .iter()
            .any(|p| p[3] >= 225 && p[1] > p[0] && p[1] > p[2]));
        assert!(pixels
            .iter()
            .any(|p| p[3] >= 225 && p[0] > 210 && p[1] > 200));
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
        app.choose_tool(Tool::Rotate);
        let ctx = egui::Context::default();
        configure(&ctx);
        let size = vec2(720.0, 520.0);
        let input = RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            dropped_files: vec![egui::DroppedFile {
                path: Some("unsupported.txt".into()),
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
        let _ = ctx.run(click(&first, "All tools"), |ctx| app.show(ctx));
        let all_tools = ctx.run(RawInput::default(), |ctx| app.show(ctx));
        let _ = ctx.run(click(&all_tools, "CREATE PDF"), |ctx| app.show(ctx));
        let creation = ctx.run(RawInput::default(), |ctx| app.show(ctx));
        let _ = ctx.run(click(&creation, "JPG to PDF"), |ctx| app.show(ctx));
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

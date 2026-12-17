//! Native batch queue. The worker and the batch library own all file writes;
//! the immediate-mode GUI only renders immutable progress messages.

use anyhow::{ensure, Context, Result};
use eframe::egui::{self, Label, RichText, Ui};
use rfd::FileDialog;
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::Ordering,
        mpsc::{self, Receiver, TryRecvError},
        Arc,
    },
};
use the_clerk::{
    batch::{run_batch, BatchItem, BatchProgress, BatchStatus, BatchSummary, CancelToken},
    image_tools::{self, Preset},
    optimize,
};

use super::{primary, ERROR, MUTED};

const LIMIT: usize = 512;
const FOLDER_SCAN_LIMIT: usize = 8192;
const PDF: &[&str] = &["pdf"];
const IMAGES: &[&str] = &["jpg", "jpeg", "png", "webp", "bmp"];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Operation {
    #[default]
    Optimize,
    Photo50,
    Image20,
}

impl Operation {
    const ALL: [Self; 3] = [Self::Optimize, Self::Photo50, Self::Image20];

    fn label(self) -> &'static str {
        match self {
            Self::Optimize => "Optimize PDFs",
            Self::Photo50 => "Photos under 50 KB (JPG)",
            Self::Image20 => "Images under 20 KB (WebP)",
        }
    }

    fn note(self) -> &'static str {
        match self {
            Self::Optimize => "Lossless. PDFs that cannot shrink are copied as-is.",
            Self::Photo50 => "JPG output. Dimensions or quality may be reduced.",
            Self::Image20 => "WebP output. Dimensions may be reduced.",
        }
    }

    fn accepts(self, path: &Path) -> bool {
        valid_extension(path, if self == Self::Optimize { PDF } else { IMAGES })
    }

    fn suffix(self) -> (&'static str, &'static str) {
        match self {
            Self::Optimize => ("-optimized", "pdf"),
            Self::Photo50 => ("-photo50", "jpg"),
            Self::Image20 => ("-image20", "webp"),
        }
    }

    fn run(self, input: &Path, staged: &Path) -> Result<()> {
        match self {
            Self::Optimize => optimize::optimize(input, staged),
            Self::Photo50 => image_tools::compress_preset(input, staged, Preset::Photo50),
            Self::Image20 => image_tools::compress_preset(input, staged, Preset::Image20),
        }
    }
}

#[derive(Default)]
enum Row {
    #[default]
    Ready,
    Queued,
    Running,
    Saved(PathBuf),
    Failed(String),
    Cancelled,
}

struct Input {
    path: PathBuf,
    canonical: PathBuf,
    row: Row,
}

enum Event {
    File(BatchProgress),
    Done(Result<BatchSummary>),
}

struct Worker {
    cancel: Arc<CancelToken>,
    rx: Receiver<Event>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

#[derive(Default)]
pub(super) struct BatchPanel {
    operation: Operation,
    inputs: Vec<Input>,
    output_dir: Option<PathBuf>,
    worker: Option<Worker>,
    message: Option<(String, bool)>,
    summary: Option<String>,
}

impl BatchPanel {
    pub(super) fn is_running(&self) -> bool {
        self.worker.is_some()
    }

    pub(super) fn request_cancel(&self) {
        if let Some(worker) = &self.worker {
            worker.cancel.store(true, Ordering::Release);
        }
    }

    /// Accept dropped files and folders. A folder adds only its immediate files.
    pub(super) fn queue_files(&mut self, paths: Vec<PathBuf>) {
        if self.is_running() || paths.is_empty() {
            return;
        }
        let mut known: HashSet<_> = self.inputs.iter().map(|i| i.canonical.clone()).collect();
        let mut files = Vec::new();
        let mut ignored = 0;
        let mut limited = false;
        let mut scanned = 0;
        for path in paths {
            if scanned >= FOLDER_SCAN_LIMIT {
                limited = true;
                break;
            }
            if path.is_dir() {
                let Ok(children) = fs::read_dir(&path) else {
                    ignored += 1;
                    continue;
                };
                let mut contents = Vec::new();
                for entry in children {
                    if scanned >= FOLDER_SCAN_LIMIT {
                        limited = true;
                        break;
                    }
                    scanned += 1;
                    match entry {
                        Ok(entry) if entry.file_type().is_ok_and(|t| t.is_file()) => {
                            contents.push(entry.path())
                        }
                        _ => {}
                    }
                }
                contents.sort();
                files.extend(contents);
            } else {
                scanned += 1;
                files.push(path);
            }
        }
        let initial = self.inputs.len();
        for path in files {
            if self.inputs.len() >= LIMIT {
                limited = true;
                break;
            }
            if !valid_extension(&path, PDF) && !valid_extension(&path, IMAGES) {
                ignored += 1;
                continue;
            }
            match path.canonicalize() {
                Ok(canonical) if canonical.is_file() && known.insert(canonical.clone()) => {
                    self.inputs.push(Input {
                        path,
                        canonical,
                        row: Row::Ready,
                    });
                }
                _ => ignored += 1,
            }
        }
        let added = self.inputs.len() - initial;
        if added != 0 {
            self.reset_results();
        }
        let message = if limited {
            format!("Added {added} files. The queue holds up to {LIMIT}; add large folders in smaller groups.")
        } else if ignored != 0 {
            format!("Added {added} files. Ignored {ignored} duplicate, unsupported or unreadable items.")
        } else if added == 0 {
            "No supported PDFs or images found in that selection.".into()
        } else {
            format!("Added {added} files.")
        };
        self.message = Some((message, added == 0));
    }

    fn reset_results(&mut self) {
        self.summary = None;
        self.message = None;
        for entry in &mut self.inputs {
            entry.row = Row::Ready;
        }
    }

    fn blocker(&self) -> Option<&'static str> {
        if self.inputs.is_empty() {
            Some("Add files to the queue.")
        } else if self.inputs.iter().any(|i| !self.operation.accepts(&i.path)) {
            Some("Remove incompatible files or switch to the matching operation.")
        } else if self.output_dir.is_none() {
            Some("Choose an output folder.")
        } else {
            None
        }
    }

    fn start(&mut self, ctx: &egui::Context) -> Result<()> {
        ensure!(!self.is_running(), "A batch is already running");
        if let Some(reason) = self.blocker() {
            anyhow::bail!("{reason}");
        }
        let output_dir = self.output_dir.clone().context("Choose an output folder")?;
        let operation = self.operation;
        let tasks = batch_items(&self.inputs, operation);
        let cancel = Arc::new(CancelToken::new(false));
        let background_cancel = Arc::clone(&cancel);
        let repaint = ctx.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("clerk-batch".into())
            .spawn(move || {
                let result = run_batch(
                    &tasks,
                    &output_dir,
                    &background_cancel,
                    |input, staged| operation.run(input, staged),
                    |progress| {
                        if tx.send(Event::File(progress)).is_err() {
                            background_cancel.store(true, Ordering::Release);
                        }
                        repaint.request_repaint();
                    },
                );
                let _ = tx.send(Event::Done(result));
                repaint.request_repaint();
            })
            .context("Couldn't start the batch worker")?;
        self.reset_results();
        for input in &mut self.inputs {
            input.row = Row::Queued;
        }
        self.worker = Some(Worker { cancel, rx });
        Ok(())
    }

    pub(super) fn poll_events(&mut self) {
        while let Some(worker) = &self.worker {
            match worker.rx.try_recv() {
                Ok(Event::File(progress)) => {
                    if let Some(input) = self.inputs.get_mut(progress.index) {
                        input.row = match progress.status {
                            BatchStatus::Started => Row::Running,
                            BatchStatus::Succeeded(path) => Row::Saved(path),
                            BatchStatus::Failed(error) => Row::Failed(error),
                            BatchStatus::Cancelled => Row::Cancelled,
                        };
                    }
                }
                Ok(Event::Done(Ok(summary))) => {
                    self.worker = None;
                    self.summary = Some(format!(
                        "{} saved · {} failed · {} cancelled",
                        summary.succeeded, summary.failed, summary.cancelled
                    ));
                    if summary.failed == 0 && summary.cancelled == 0 {
                        self.message = None;
                    }
                }
                Ok(Event::Done(Err(error))) => {
                    self.worker = None;
                    self.stop_pending();
                    self.message = Some((format!("Batch stopped: {error:#}"), true));
                }
                Err(TryRecvError::Disconnected) => {
                    self.worker = None;
                    self.stop_pending();
                    self.message = Some(("Batch worker stopped unexpectedly. Check the output folder for files already saved.".into(), true));
                }
                Err(TryRecvError::Empty) => break,
            }
        }
    }

    fn stop_pending(&mut self) {
        for input in &mut self.inputs {
            if matches!(input.row, Row::Queued | Row::Running) {
                input.row = Row::Cancelled;
            }
        }
    }

    pub(super) fn browse(&mut self) {
        if !self.is_running() {
            if let Some(paths) = FileDialog::new()
                .set_title("Add files to the batch")
                .add_filter(
                    "PDFs and images",
                    &["pdf", "jpg", "jpeg", "png", "webp", "bmp"],
                )
                .pick_files()
            {
                self.queue_files(paths);
            }
        }
    }

    pub(super) fn show(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        self.poll_events();
        let idle = !self.is_running();
        ui.label(RichText::new("Batch processing").size(27.0).strong());
        ui.label(RichText::new("Run one operation on several files. Originals and existing outputs are never overwritten.").color(MUTED));
        ui.add_space(12.0);
        ui.add_enabled_ui(idle, |ui| {
            let before = self.operation;
            egui::ComboBox::from_id_salt("batch-operation")
                .selected_text(self.operation.label())
                .show_ui(ui, |ui| {
                    for operation in Operation::ALL {
                        ui.selectable_value(&mut self.operation, operation, operation.label());
                    }
                });
            if self.operation != before {
                self.reset_results();
            }
            ui.label(RichText::new(self.operation.note()).color(MUTED));
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                if ui.button("Add files…").clicked() {
                    self.browse();
                }
                if ui
                    .button("Add folder…")
                    .on_hover_text("Add files directly inside the folder (not subfolders)")
                    .clicked()
                {
                    if let Some(folder) = FileDialog::new()
                        .set_title("Add files from a folder")
                        .pick_folder()
                    {
                        self.queue_files(vec![folder]);
                    }
                }
                if ui
                    .add_enabled(!self.inputs.is_empty(), egui::Button::new("Clear list"))
                    .clicked()
                {
                    self.inputs.clear();
                    self.reset_results();
                }
            });
            ui.horizontal_wrapped(|ui| {
                if ui.button("Output folder…").clicked() {
                    if let Some(folder) = FileDialog::new()
                        .set_title("Choose where to save the batch")
                        .pick_folder()
                    {
                        self.output_dir = Some(folder);
                        self.reset_results();
                    }
                }
                ui.label(
                    RichText::new(self.output_dir.as_ref().map_or_else(
                        || "No output folder selected".to_owned(),
                        |p| p.display().to_string(),
                    ))
                    .color(MUTED),
                );
            });
        });

        ui.add_space(10.0);
        if self.inputs.is_empty() {
            ui.label("Drop PDF or image files here, or add them using the buttons.");
        } else {
            ui.label(RichText::new(format!("Files ({})", self.inputs.len())).strong());
            let mut remove = None;
            egui::ScrollArea::vertical()
                .id_salt("batch-queue")
                .max_height(260.0)
                .show(ui, |ui| {
                    for (index, input) in self.inputs.iter().enumerate() {
                        let name = input.path.file_name().unwrap_or(input.path.as_os_str());
                        ui.push_id(index, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                if idle
                                    && ui
                                        .small_button("Remove")
                                        .on_hover_text("Remove this file from the queue")
                                        .clicked()
                                {
                                    remove = Some(index);
                                }
                                ui.add(Label::new(name.to_string_lossy()))
                                    .on_hover_text(input.path.display().to_string());
                                let (label, detail, is_error) = match &input.row {
                                    Row::Ready if !self.operation.accepts(&input.path) => {
                                        ("Incompatible format", None, true)
                                    }
                                    Row::Ready => ("Ready", None, false),
                                    Row::Queued => ("Queued", None, false),
                                    Row::Running => ("Processing", None, false),
                                    Row::Saved(path) => {
                                        ("Saved", Some(path.display().to_string()), false)
                                    }
                                    Row::Failed(error) => ("Failed", Some(error.clone()), true),
                                    Row::Cancelled => ("Cancelled", None, false),
                                };
                                let label = RichText::new(label).small().color(if is_error {
                                    ERROR
                                } else {
                                    MUTED
                                });
                                let response = ui.label(label);
                                if let Some(detail) = detail {
                                    response.on_hover_text(&detail);
                                    if is_error {
                                        ui.label(RichText::new(detail).small().color(ERROR));
                                    }
                                }
                            });
                        });
                    }
                });
            if let Some(index) = remove {
                self.inputs.remove(index);
                self.reset_results();
            }
        }

        if self.inputs.iter().any(|i| !matches!(i.row, Row::Ready)) {
            let finished = self
                .inputs
                .iter()
                .filter(|i| matches!(i.row, Row::Saved(_) | Row::Failed(_)))
                .count();
            let total = self.inputs.len();
            ui.add_space(8.0);
            ui.add(
                egui::ProgressBar::new(finished as f32 / total.max(1) as f32)
                    .text(format!("{finished} of {total} processed")),
            );
        }
        if let Some(summary) = &self.summary {
            ui.label(summary);
        }
        if let Some((message, error)) = &self.message {
            ui.label(RichText::new(message).color(if *error { ERROR } else { MUTED }));
        }
        ui.add_space(10.0);
        if let Some(worker) = &self.worker {
            let cancelling = worker.cancel.load(Ordering::Acquire);
            let requested = ui
                .add_enabled(!cancelling, egui::Button::new("Cancel batch"))
                .clicked();
            if requested {
                self.request_cancel();
                ctx.request_repaint();
            }
            if cancelling || requested {
                ui.label("Cancelling. Waiting for the current operation to return. Unpublished work is discarded. Files already saved will stay.");
            } else {
                ui.label(
                    RichText::new("Files already saved will stay if you cancel.").color(MUTED),
                );
            }
        } else {
            let blocker = self.blocker();
            if primary(ui, "Run batch", blocker.is_none()).clicked() {
                if let Err(error) = self.start(ctx) {
                    self.message = Some((format!("{error:#}"), true));
                }
            }
            if let Some(blocker) = blocker {
                ui.label(RichText::new(blocker).color(MUTED));
            }
        }
    }
}

fn valid_extension(path: &Path, valid: &[&str]) -> bool {
    path.extension()
        .is_some_and(|ext| valid.iter().any(|name| ext.eq_ignore_ascii_case(name)))
}

/// Name copies consistently, disambiguating equal basenames from different
/// folders without ever taking permission to overwrite an existing output.
fn batch_items(inputs: &[Input], operation: Operation) -> Vec<BatchItem> {
    let (suffix, extension) = operation.suffix();
    let mut used = HashSet::new();
    inputs
        .iter()
        .map(|input| {
            let stem = portable_stem(&input.path);
            let mut output_name = format!("{stem}{suffix}.{extension}");
            let mut next = 2;
            while !used.insert(output_name.to_lowercase()) {
                output_name = format!("{stem}{suffix}-{next}.{extension}");
                next += 1;
            }
            BatchItem {
                input: input.path.clone(),
                output_name: PathBuf::from(output_name),
            }
        })
        .collect()
}

fn portable_stem(input: &Path) -> String {
    let original = input.file_stem().unwrap_or_default().to_string_lossy();
    let mut cleaned = String::new();
    for c in original.chars() {
        let c = if c.is_control()
            || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        {
            '_'
        } else {
            c
        };
        if cleaned.len() + c.len_utf8() > 160 {
            break;
        }
        cleaned.push(c);
    }
    let base = cleaned.trim_matches([' ', '.']);
    if base.is_empty() {
        return "Document".into();
    }
    // A dotted source such as CON.archive.pdf is valid on Unix, but its
    // first stem component would be a device name on Windows.
    let first = base
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    if matches!(
        first.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|p| {
        first.strip_prefix(p).is_some_and(|suffix| {
            matches!(
                suffix,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    }) {
        format!("_{base}")
    } else {
        base.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_distinct_case_insensitively_and_use_preset_extension() {
        let inputs = ["one/Photo.PNG", "two/photo.png"].map(|path| Input {
            path: path.into(),
            canonical: path.into(),
            row: Row::Ready,
        });
        let actual = batch_items(&inputs, Operation::Image20);
        assert_eq!(actual[0].output_name, Path::new("Photo-image20.webp"));
        assert_eq!(actual[1].output_name, Path::new("photo-image20-2.webp"));
        assert!(Operation::Image20.accepts(&inputs[0].path));
        assert!(!Operation::Optimize.accepts(&inputs[0].path));
    }

    #[test]
    fn folder_queue_is_nonrecursive_and_deduplicates_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let nested = dir.path().join("nested");
        fs::create_dir(&nested)?;
        let image = dir.path().join("uploaded.JPG");
        fs::write(&image, b"chosen by extension, validated at run time")?;
        fs::write(dir.path().join("notes.txt"), b"not a supported file")?;
        fs::write(nested.join("inner.pdf"), b"not selected by folder picker")?;
        let mut pane = BatchPanel::default();
        pane.queue_files(vec![dir.path().to_owned(), image.clone()]);
        assert_eq!(pane.inputs.len(), 1);
        assert_eq!(pane.inputs[0].path, image);
        assert!(pane.blocker().unwrap().contains("incompatible"));
        Ok(())
    }

    #[test]
    fn rendered_names_are_portable_and_bounded() {
        assert_eq!(portable_stem(Path::new("CON.old.pdf")), "_CON.old");
        assert_eq!(portable_stem(Path::new("Bad<name>.pdf")), "Bad_name_");
        assert_eq!(
            portable_stem(Path::new(&format!("{}.png", "海🌿".repeat(40)))).len(),
            157
        );
    }

    #[test]
    fn real_worker_saves_valid_file_and_keeps_existing_destination() -> Result<()> {
        use std::{
            thread,
            time::{Duration, Instant},
        };
        let dir = tempfile::tempdir()?;
        let output = dir.path().join("batch-output");
        fs::create_dir(&output)?;
        let first = dir.path().join("first.png");
        let second = dir.path().join("second.png");
        let image = image::RgbImage::from_pixel(64, 64, image::Rgb([12, 48, 91]));
        image.save(&first)?;
        image.save(&second)?;
        let original = fs::read(&first)?;
        let old = output.join("second-photo50.jpg");
        fs::write(&old, b"pre-existing contents")?;
        let mut pane = BatchPanel {
            operation: Operation::Photo50,
            output_dir: Some(output.clone()),
            ..BatchPanel::default()
        };
        pane.queue_files(vec![first.clone(), second]);
        pane.start(&egui::Context::default())?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while pane.is_running() && Instant::now() < deadline {
            pane.poll_events();
            thread::sleep(Duration::from_millis(3));
        }
        assert!(!pane.is_running(), "batch worker did not report completion");
        assert!(pane.summary.unwrap().contains("1 saved · 1 failed"));
        assert!(matches!(pane.inputs[0].row, Row::Saved(_)));
        assert!(matches!(pane.inputs[1].row, Row::Failed(_)));
        let saved = output.join("first-photo50.jpg");
        assert!(fs::metadata(&saved)?.len() < 50_000);
        let decoded = image::open(saved)?;
        assert_eq!((decoded.width(), decoded.height()), (64, 64));
        assert_eq!(fs::read(&old)?, b"pre-existing contents");
        assert_eq!(fs::read(&first)?, original);
        assert_eq!(fs::read_dir(&output)?.count(), 2);
        Ok(())
    }

    #[test]
    fn cancellation_preserves_retained_success_and_updates_pending_rows() {
        let (tx, rx) = mpsc::channel();
        let mut pane = BatchPanel {
            inputs: ["one.pdf", "two.pdf"]
                .map(|name| Input {
                    path: name.into(),
                    canonical: name.into(),
                    row: Row::Queued,
                })
                .into(),
            worker: Some(Worker {
                cancel: Arc::new(CancelToken::new(false)),
                rx,
            }),
            ..BatchPanel::default()
        };
        let tasks = batch_items(&pane.inputs, Operation::Optimize);
        pane.request_cancel();
        assert!(pane.worker.as_ref().unwrap().cancel.load(Ordering::Acquire));
        tx.send(Event::File(BatchProgress {
            index: 0,
            total: 2,
            item: tasks[0].clone(),
            status: BatchStatus::Succeeded("one-optimized.pdf".into()),
        }))
        .unwrap();
        tx.send(Event::File(BatchProgress {
            index: 1,
            total: 2,
            item: tasks[1].clone(),
            status: BatchStatus::Cancelled,
        }))
        .unwrap();
        tx.send(Event::Done(Ok(BatchSummary {
            succeeded: 1,
            failed: 0,
            cancelled: 1,
        })))
        .unwrap();
        pane.poll_events();
        assert!(!pane.is_running());
        assert!(matches!(pane.inputs[0].row, Row::Saved(_)));
        assert!(matches!(pane.inputs[1].row, Row::Cancelled));
        assert!(pane.summary.unwrap().contains("1 saved"));
    }
}

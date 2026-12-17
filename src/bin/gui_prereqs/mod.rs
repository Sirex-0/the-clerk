//! Opt-in checks for the commands used by the selected PDF tool. A check
//! starts only version/language probes, never reads a PDF or runs conversion.
use std::{
    fs::File,
    io::{Read, Seek},
    process::{Command, Stdio},
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::{Duration, Instant},
};

use eframe::egui::{self, RichText, Ui};
use the_clerk::local_tools;

use super::{Tool, ACCENT, ERROR, MUTED};

const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const LANG_LIMIT: u64 = 32 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Check {
    Render,
    Extract,
    Thumbnails,
    Ocr { deskew: bool },
}

fn check_for(tool: Tool, deskew: bool) -> Option<Check> {
    match tool {
        Tool::Jpg | Tool::Slides | Tool::Compare | Tool::Redact => Some(Check::Render),
        Tool::Word | Tool::Excel | Tool::Html => Some(Check::Extract),
        Tool::Select => Some(Check::Thumbnails),
        Tool::Ocr => Some(Check::Ocr { deskew }),
        _ => None,
    }
}

const RENDER: &[&str] = &["pdfinfo", "pdftoppm"];
const EXTRACT: &[&str] = &["pdftotext"];
const OCR_PORTABLE: &[&str] = &["pdfinfo", "pdftotext", "pdftoppm", "tesseract"];
const OCR_EXTERNAL: &[&str] = &["pdfinfo", "pdftotext", "tesseract", "ocrmypdf"];

fn commands(check: Check, portable: bool) -> &'static [&'static str] {
    match check {
        Check::Render | Check::Thumbnails => RENDER,
        Check::Extract => EXTRACT,
        Check::Ocr { deskew: false } if portable => OCR_PORTABLE,
        Check::Ocr { .. } => OCR_EXTERNAL,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Ready,
    Missing,
    Failed(Option<i32>),
    TimedOut,
    Unavailable,
}

struct CheckResult {
    name: &'static str,
    bundled: bool,
    outcome: Outcome,
}

struct Report {
    mode: Check,
    checked: Vec<CheckResult>,
    languages: Option<Vec<String>>,
}

struct Pending {
    rx: Receiver<Report>,
}

#[derive(Default)]
pub(super) struct Panel {
    pending: Option<Pending>,
    last: Option<Report>,
    problem: Option<&'static str>,
}

impl Panel {
    fn poll(&mut self) {
        let Some(pending) = &self.pending else { return };
        match pending.rx.try_recv() {
            Ok(report) => {
                self.last = Some(report);
                self.pending = None;
            }
            Err(TryRecvError::Disconnected) => {
                self.pending = None;
                self.problem = Some("The tool check stopped. Try again.");
            }
            Err(TryRecvError::Empty) => {}
        }
    }

    fn start(&mut self, mode: Check, ctx: &egui::Context) {
        let ctx = ctx.clone();
        let (send, rx) = mpsc::channel();
        self.problem = None;
        match thread::Builder::new()
            .name("clerk-tool-check".into())
            .spawn(move || {
                let _ = send.send(check_local(mode));
                ctx.request_repaint();
            }) {
            Ok(_) => self.pending = Some(Pending { rx }),
            Err(_) => self.problem = Some("The tool check could not start."),
        }
    }

    pub(super) fn show(&mut self, ui: &mut Ui, tool: Tool, deskew: bool, language: &str) {
        self.poll();
        let Some(mode) = check_for(tool, deskew) else {
            return;
        };
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    self.pending.is_none(),
                    egui::Button::new("Check local tools"),
                )
                .on_hover_text(
                    "Checks only the PDF tools needed here; does not open or edit your file",
                )
                .clicked()
            {
                self.start(mode, ui.ctx());
            }
            if self.pending.is_some() {
                ui.spinner();
                ui.label(RichText::new("Checking…").small().color(MUTED));
            }
        });
        if let Some(problem) = self.problem {
            ui.label(RichText::new(problem).small().color(ERROR));
        }
        if let Some(report) = &self.last {
            if report.mode != mode {
                return;
            }
            for row in &report.checked {
                let origin = if row.bundled {
                    "installed with The Clerk"
                } else {
                    "system"
                };
                let (detail, color) = match row.outcome {
                    Outcome::Ready => (format!("responded ({origin})"), ACCENT),
                    Outcome::Missing => ("not found".into(), ERROR),
                    Outcome::Failed(Some(code)) => {
                        (format!("did not start successfully ({code})"), ERROR)
                    }
                    Outcome::Failed(None) | Outcome::Unavailable => {
                        ("could not start".into(), ERROR)
                    }
                    Outcome::TimedOut => ("did not respond within 3 seconds".into(), ERROR),
                };
                ui.label(
                    RichText::new(format!("{}: {detail}", row.name))
                        .small()
                        .color(color),
                );
            }
            if let Some(installed) = &report.languages {
                let missing = language
                    .trim()
                    .split('+')
                    .filter(|code| !code.is_empty() && !installed.iter().any(|known| known == code))
                    .count();
                if missing > 0 {
                    ui.label(RichText::new("Some selected OCR language packs were not found. Choose an installed code or add its language data.").small().color(ERROR));
                }
                if !installed.is_empty() {
                    let list = installed
                        .iter()
                        .take(10)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ");
                    ui.label(
                        RichText::new(format!("OCR languages: {list}"))
                            .small()
                            .color(MUTED),
                    );
                }
            }
            if report
                .checked
                .iter()
                .any(|row| row.outcome != Outcome::Ready)
            {
                ui.label(RichText::new(repair_hint(mode)).small().color(MUTED));
            }
        }
    }
}

fn repair_hint(mode: Check) -> &'static str {
    match mode {
        Check::Thumbnails => "Poppler is needed for thumbnails. You can still enter page numbers manually.",
        Check::Render | Check::Extract => "Install Poppler or repair the tools in your Clerk setup, then restart The Clerk.",
        Check::Ocr { deskew: true } => "Deskew needs a local OCRmyPDF installation and its dependencies. Try basic OCR with deskew off if your setup supports it.",
        Check::Ocr { deskew: false } => "Check Poppler, Tesseract and language data. Without portable OCR tools, scanned pages require a local OCRmyPDF installation too.",
    }
}

fn check_local(mode: Check) -> Report {
    let portable = OCR_PORTABLE
        .iter()
        .all(|name| local_tools::bundled_tool(name).is_some())
        && local_tools::bundled_tessdata().is_some();
    let mut languages = None;
    let mut checked = Vec::new();
    for &name in commands(mode, portable) {
        let bundled = local_tools::bundled_tool(name).is_some();
        let mut command = local_tools::command(name);
        let capture = if name == "tesseract" {
            command.arg("--list-langs");
            tempfile::tempfile().ok()
        } else {
            command.arg(if RENDER.contains(&name) || EXTRACT.contains(&name) {
                "-v"
            } else {
                "--version"
            });
            None
        };
        let outcome = run_probe(&mut command, capture.as_ref());
        if outcome == Outcome::Ready {
            if let Some(mut file) = capture {
                if file.rewind().is_ok() {
                    let mut text = String::new();
                    if (&mut file)
                        .take(LANG_LIMIT + 1)
                        .read_to_string(&mut text)
                        .is_ok()
                        && text.len() as u64 <= LANG_LIMIT
                    {
                        languages = Some(parse_languages(&text));
                    }
                }
            }
        }
        checked.push(CheckResult {
            name,
            bundled,
            outcome,
        });
    }
    Report {
        mode,
        checked,
        languages,
    }
}

fn parse_languages(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|name| {
            !name.is_empty()
                && name.len() <= 32
                && name.as_bytes()[0].is_ascii_alphanumeric()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
        .take(256)
        .map(str::to_owned)
        .collect()
}

fn run_probe(command: &mut Command, capture: Option<&File>) -> Outcome {
    let stdout = match capture {
        Some(file) => match file.try_clone() {
            Ok(file) => Stdio::from(file),
            Err(_) => return Outcome::Unavailable,
        },
        None => Stdio::null(),
    };
    let mut child = match command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(stdout)
        .spawn()
    {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Outcome::Missing,
        Err(_) => return Outcome::Unavailable,
    };
    let start = Instant::now();
    loop {
        if capture.is_some_and(|file| file.metadata().is_ok_and(|meta| meta.len() > LANG_LIMIT)) {
            let _ = child.kill();
            let _ = child.wait();
            return Outcome::Unavailable;
        }
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Outcome::Ready,
            Ok(Some(status)) => return Outcome::Failed(status.code()),
            Ok(None) if start.elapsed() < PROBE_TIMEOUT => thread::sleep(Duration::from_millis(30)),
            result => {
                let _ = child.kill();
                let _ = child.wait();
                return if result.is_ok() {
                    Outcome::TimedOut
                } else {
                    Outcome::Unavailable
                };
            }
        }
    }
}

/// Distinguish an executable launch failure from an invalid/encrypted PDF.
pub(super) fn failure_help(message: &str) -> Option<&'static str> {
    let lower = message.to_ascii_lowercase();
    if lower.starts_with("output already exists") {
        return None;
    }
    let launch = [
        "could not run",
        "cannot run",
        "could not start",
        "cannot start",
        "not on path",
        "cannot find",
        "missing",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase));
    if lower.contains("tesseract")
        && lower.contains("language")
        && (lower.contains("not installed")
            || lower.contains("could not list")
            || lower.contains("language pack"))
    {
        return Some("Check the installed Tesseract language packs and choose their codes in OCR. English is eng when available.");
    }
    if lower.contains("ocrmypdf") && (launch || lower.contains("deskew")) {
        return Some("Deskew and OCR fallback require a local OCRmyPDF installation and its dependencies. Turn off deskew to try basic OCR if available.");
    }
    if lower.contains("tesseract") && launch {
        return Some("Tesseract could not start. Repair the OCR tools in your Clerk setup, or install Tesseract and its language data, then restart The Clerk.");
    }
    if (lower.contains("poppler")
        || ["pdfinfo", "pdftoppm", "pdftotext"]
            .iter()
            .any(|name| lower.contains(name)))
        && (launch || lower.contains("install poppler"))
    {
        return Some("Poppler could not start. Repair the PDF tools in your Clerk setup, or add Poppler’s executable folder to PATH, then restart The Clerk.");
    }
    if (lower.contains("libreoffice") || lower.contains("soffice")) && launch {
        return Some("This conversion needs LibreOffice. Install it, make soffice available, and restart The Clerk.");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_only_names_tools_for_this_operation() {
        assert_eq!(
            commands(check_for(Tool::Compare, false).unwrap(), false),
            RENDER
        );
        assert_eq!(
            commands(check_for(Tool::Word, false).unwrap(), false),
            EXTRACT
        );
        assert_eq!(check_for(Tool::Replace, false), None);
        assert_eq!(check_for(Tool::Optimize, false), None);
        assert_eq!(commands(Check::Ocr { deskew: false }, true), OCR_PORTABLE);
        assert_eq!(commands(Check::Ocr { deskew: true }, true), OCR_EXTERNAL);
    }

    #[test]
    fn missing_pdfinfo_has_recovery_but_damaged_input_does_not_get_install_advice() {
        assert!(failure_help(
            "Cannot start Poppler (pdfinfo). Install it and add it to PATH: file not found"
        )
        .unwrap()
        .contains("restart The Clerk"));
        assert!(failure_help(
            "Could not run pdftoppm. Install Poppler and add its bin folder to PATH"
        )
        .unwrap()
        .contains("Poppler"));
        assert!(failure_help("pdftoppm failed (1). Check that the PDF is unlocked").is_none());
        assert!(failure_help("Cannot start OCRmyPDF")
            .unwrap()
            .contains("deskew"));
        assert!(failure_help("Tesseract language 'hin' is not installed")
            .unwrap()
            .contains("language packs"));
        assert!(failure_help("Output already exists: missing Poppler notes.pdf").is_none());
        assert_eq!(
            parse_languages("List of languages (2):\neng\nchi_sim\n"),
            ["eng", "chi_sim"]
        );
    }

    #[test]
    fn unavailable_executable_is_not_reported_as_ready() {
        let folder = tempfile::tempdir().unwrap();
        let mut executable = Command::new(folder.path().join("missing-tool.exe"));
        assert_eq!(run_probe(&mut executable, None), Outcome::Missing);
    }
}

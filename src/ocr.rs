//! Local searchable PDF OCR. The Windows bundle adds verified invisible text
//! without replacing the visible scan. Separately installed OCRmyPDF provides
//! advanced OCR such as deskew, which can alter the visible page image.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use tempfile::{tempdir, NamedTempFile};

use crate::local_tools;

mod bundled;

const MAX_PDF: u64 = 256 * 1024 * 1024;
const MAX_OUTPUT: u64 = 512 * 1024 * 1024;
const MAX_TEXT: u64 = 16 * 1024 * 1024;
const MAX_PAGES: usize = 200;
const MAX_PIXELS: f64 = 60_000_000.0;
const BUNDLED_OCR_TOOLS: [&str; 4] = ["pdfinfo", "pdftotext", "pdftoppm", "tesseract"];

#[derive(Clone, Debug)]
pub struct OcrOptions {
    /// Installed Tesseract codes separated by '+'; for example, eng+hin.
    pub languages: String,
    /// Minimum sampling resolution, not an assertion about original detail.
    pub dpi: u32,
    /// Straighten tilted scans. This can change the visible page image.
    pub deskew: bool,
}

impl Default for OcrOptions {
    fn default() -> Self {
        Self {
            languages: "eng".into(),
            dpi: 300,
            deskew: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OcrReport {
    pub total_pages: usize,
    pub recognized_pages: usize,
    pub skipped_text_pages: usize,
    /// Pages without extractable text, including blank or unreadable pages.
    pub empty_pages: usize,
    /// One-based page numbers with no extractable text in the output.
    pub pages_without_text: Vec<usize>,
}

/// Write a new searchable PDF using local OCR and Poppler.
/// Pages with selectable text are preserved rather than OCRed again.
pub fn searchable_pdf(input: &Path, output: &Path, options: &OcrOptions) -> Result<OcrReport> {
    let languages = validate_options(options)?;
    ensure!(
        !output.try_exists()?,
        "Output already exists: {}",
        output.display()
    );
    // A damaged portable install is not an instruction to use a different
    // renderer or OCR engine from PATH. Advanced deskew is explicitly external.
    let verified_bundle = if options.deskew {
        None
    } else {
        bundled_ocr_data()?
    };
    let work = tempdir()?;
    let work_path = std::path::absolute(work.path())?;
    let source = work_path.join("source.pdf");
    let destination = work_path.join("searchable.pdf");
    stage_source(input, &source)?;

    // Ask the independent reader to check page geometry and text before any
    // OCR. Reject overlarge pages rather than silently dropping them.
    let input_sizes = page_sizes(&source, &work_path)?;
    let count = input_sizes.len();
    let original_text = read_pdf_text(&source, &work_path, count)?;
    let all_text = original_text.iter().all(|page| has_text(page));
    let report;
    let result_path;
    if all_text {
        report = compare_text(&original_text, &original_text)?;
        result_path = &source;
    } else {
        for (i, &(w, h)) in input_sizes.iter().enumerate() {
            if !has_text(&original_text[i]) {
                let scale = f64::from(options.dpi) / 72.0;
                ensure!(
                    (w * scale).ceil() * (h * scale).ceil() <= MAX_PIXELS,
                    "Page {} is too large for OCR at {} DPI. Choose a lower resolution",
                    i + 1,
                    options.dpi
                );
            }
        }
        let use_bundle = verified_bundle.is_some();
        let bundled_data = verified_bundle.or_else(available_bundle_data);
        let mut tessdata = match &bundled_data {
            Some(dir) => Some(dir.clone()),
            None => explicit_tessdata()?,
        };
        let mut installed = list_languages(&work_path, tessdata.as_deref())?;
        if bundled_data.is_some()
            && languages
                .iter()
                .any(|language| !installed.contains(*language))
        {
            // An unrelated or stale system environment must not break the
            // shipped language packs. An explicit, usable alternate data
            // folder can still supply languages absent from the bundle.
            if let Some(other) = explicit_tessdata()?
                .filter(|dir| Some(dir) != bundled_data.as_ref() && dir.is_dir())
            {
                let alternative = list_languages(&work_path, Some(&other))?;
                if languages
                    .iter()
                    .all(|language| alternative.contains(*language))
                {
                    installed = alternative;
                    tessdata = Some(other);
                }
            }
        }
        for language in languages {
            ensure!(
                installed.contains(language),
                "Tesseract language '{language}' is not installed. Install that language pack or select an installed language"
            );
        }
        if use_bundle {
            if let Some(dir) = &tessdata {
                require_ocr_font(dir)?;
            }
            bundled::overlay(
                &source,
                &destination,
                &work_path,
                &input_sizes,
                &original_text,
                options,
                tessdata.as_deref(),
            )?;
        } else {
            let mut cli = local_tools::command("ocrmypdf");
            cli.args([
                "--skip-text",
                "--output-type",
                "pdf",
                "--optimize",
                "0",
                "--jobs",
                "2",
                "--tesseract-oem",
                "1",
                "--tesseract-timeout",
                "180",
                "--tesseract-non-ocr-timeout",
                "45",
                "--skip-big",
                "60",
                "--max-image-mpixels",
                "80",
                "--quiet",
            ])
            .args(["--oversample", &options.dpi.to_string()])
            .args(["--language", &options.languages])
            .env("OMP_THREAD_LIMIT", "1");
            if let Some(tesseract) = local_tools::bundled_tool("tesseract") {
                if let Some(bin) = tesseract.parent() {
                    let old = std::env::var_os("PATH").unwrap_or_default();
                    let path = std::env::join_paths(
                        std::iter::once(bin.to_path_buf()).chain(std::env::split_paths(&old)),
                    )
                    .context("Cannot set the local OCR subprocess path")?;
                    cli.env("PATH", path);
                }
                if let Some(tessdata) = &tessdata {
                    cli.env("TESSDATA_PREFIX", tessdata);
                }
            }
            if installed.contains("osd") {
                cli.args(["--rotate-pages", "--rotate-pages-threshold", "12.0"]);
            }
            if options.deskew {
                cli.arg("--deskew");
            }
            let time_limit = Duration::from_secs((180 + count as u64 * 120).min(1800));
            let status = run(
                cli.arg(&source).arg(&destination),
                "OCRmyPDF",
                &work_path,
                None,
                time_limit,
            )?;
            check_ocr_status(status)?;
        }

        let verified_sizes = page_sizes(&destination, &work_path)?;
        ensure!(
            verified_sizes.len() == count
                && input_sizes
                    .iter()
                    .zip(verified_sizes)
                    .all(|(&left, right)| same_size(left, right)),
            "Could not verify all page sizes in the OCR output"
        );
        let recognized = read_pdf_text(&destination, &work_path, count)?;
        report = compare_text(&original_text, &recognized)?;
        ensure!(
            report.recognized_pages + report.skipped_text_pages > 0,
            "No searchable text was found. Check the language, scan clarity and whether deskew is needed"
        );
        result_path = &destination;
    }
    publish(result_path, output)?;
    Ok(report)
}

fn validate_options(options: &OcrOptions) -> Result<Vec<&str>> {
    ensure!(
        (200..=600).contains(&options.dpi),
        "Choose an OCR resolution from 200 to 600 DPI"
    );
    let languages: Vec<_> = options.languages.split('+').collect();
    ensure!(
        languages.len() <= 8
            && languages.iter().all(|s| *s != "osd" && valid_language(s))
            && languages.iter().copied().collect::<HashSet<_>>().len() == languages.len(),
        "Enter up to 8 distinct Tesseract language codes, joined with '+' (for example, eng+hin)"
    );
    Ok(languages)
}

fn valid_language(language: &str) -> bool {
    let code = language.strip_prefix("script/").unwrap_or(language);
    !code.is_empty()
        && code.len() <= 32
        && code.as_bytes()[0].is_ascii_alphanumeric()
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn explicit_tessdata() -> Result<Option<PathBuf>> {
    // Respect a caller's explicit language directory, even when launching
    // the bundled engine. Resolve it before spawning into the private work dir.
    std::env::var_os("TESSDATA_PREFIX")
        .filter(|dir| !dir.is_empty())
        .map(|dir| std::path::absolute(PathBuf::from(dir)).context("Invalid TESSDATA_PREFIX"))
        .transpose()
}

fn require_ocr_font(dir: &Path) -> Result<()> {
    let font = dir.join("pdf.ttf");
    let meta = std::fs::symlink_metadata(&font)
        .with_context(|| format!("Missing Tesseract PDF font: {}", font.display()))?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            meta.file_attributes() & 0x400 == 0,
            "Tesseract PDF font must not be a reparse point"
        );
    }
    ensure!(
        meta.file_type().is_file() && (1..=1024 * 1024).contains(&meta.len()),
        "Invalid Tesseract PDF font: {}",
        font.display()
    );
    Ok(())
}

fn missing_bundle_parts(
    tools: [bool; BUNDLED_OCR_TOOLS.len()],
    data: bool,
    pdf_font: bool,
) -> Vec<&'static str> {
    if !data && !tools.into_iter().any(|found| found) {
        return Vec::new(); // No app-local bundle: a legacy PATH install is legitimate.
    }
    let mut missing: Vec<_> = BUNDLED_OCR_TOOLS
        .into_iter()
        .zip(tools)
        .filter_map(|(name, found)| (!found).then_some(name))
        .collect();
    if !data {
        missing.push("tessdata");
    } else if !pdf_font {
        missing.push("tessdata/pdf.ttf");
    }
    missing
}

fn bundled_ocr_data() -> Result<Option<PathBuf>> {
    let data = local_tools::bundled_tessdata();
    let tools = BUNDLED_OCR_TOOLS.map(|tool| local_tools::bundled_tool(tool).is_some());
    let pdf_font = data
        .as_ref()
        .is_some_and(|dir| require_ocr_font(dir).is_ok());
    let missing = missing_bundle_parts(tools, data.is_some(), pdf_font);
    ensure!(
        missing.is_empty(),
        "Bundled OCR tools incomplete (missing or damaged: {}). Reinstall or repair The Clerk.",
        missing.join(", ")
    );
    Ok(data)
}

fn available_bundle_data() -> Option<PathBuf> {
    local_tools::bundled_tool("tesseract").and_then(|_| local_tools::bundled_tessdata())
}

#[cfg(test)]
fn installed_languages(work: &Path) -> Result<HashSet<String>> {
    let data = match available_bundle_data() {
        Some(dir) => Some(dir),
        None => explicit_tessdata()?,
    };
    list_languages(work, data.as_deref())
}

fn list_languages(work: &Path, data: Option<&Path>) -> Result<HashSet<String>> {
    let mut cli = local_tools::command("tesseract");
    if let Some(dir) = data {
        cli.arg("--tessdata-dir").arg(dir);
    }
    let (output, status) = capture(cli.arg("--list-langs"), "Tesseract", work, 128 * 1024)?;
    ensure!(
        status.success(),
        "Tesseract could not list its installed language packs"
    );
    Ok(output
        .lines()
        .map(str::trim)
        .filter(|line| valid_language(line))
        .map(str::to_owned)
        .collect())
}

fn stage_source(input: &Path, staged: &Path) -> Result<()> {
    let file = File::open(input).with_context(|| format!("Cannot read {}", input.display()))?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= MAX_PDF,
        "Choose a PDF file no larger than 256 MiB"
    );
    let mut source = file.take(MAX_PDF + 1);
    let mut prefix = [0; 5];
    source
        .read_exact(&mut prefix)
        .context("Input is not a PDF")?;
    ensure!(&prefix == b"%PDF-", "Input is not a PDF");
    let mut out = File::create(staged)?;
    out.write_all(&prefix)?;
    ensure!(
        io::copy(&mut source, &mut out)? + prefix.len() as u64 <= MAX_PDF,
        "Input PDF exceeds 256 MiB"
    );
    Ok(())
}

fn page_sizes(pdf: &Path, work: &Path) -> Result<Vec<(f64, f64)>> {
    let (info, status) = capture(
        local_tools::command("pdfinfo")
            .args(["-f", "1", "-l", &MAX_PAGES.to_string(), "-box"])
            .arg(pdf),
        "Poppler (pdfinfo)",
        work,
        256 * 1024,
    )?;
    ensure!(
        status.success(),
        "Cannot read PDF pages. Check that the file is valid and unlocked"
    );
    ensure!(
        info.lines()
            .find_map(|line| line.strip_prefix("Encrypted:"))
            .is_some_and(|value| value.trim() == "no"),
        "Unlock the PDF before applying OCR"
    );
    let count = info
        .lines()
        .find_map(|line| line.strip_prefix("Pages:"))
        .context("Cannot determine PDF page count")?
        .trim()
        .parse::<usize>()?;
    ensure!(
        (1..=MAX_PAGES).contains(&count),
        "Choose a PDF with 1 to {MAX_PAGES} pages"
    );
    let mut sizes = Vec::new();
    for line in info.lines().filter(|line| line.starts_with("Page ")) {
        let mut fields = line.split_whitespace();
        if let (Some("Page"), Some(page), Some("size:"), Some(w), Some("x"), Some(h), Some("pts")) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) {
            ensure!(
                page.parse::<usize>()? == sizes.len() + 1,
                "Unexpected PDF page order"
            );
            let (w, h) = (w.parse::<f64>()?, h.parse::<f64>()?);
            ensure!(
                w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0,
                "Invalid PDF page size"
            );
            sizes.push((w, h));
        }
    }
    ensure!(sizes.len() == count, "Cannot verify PDF page dimensions");
    Ok(sizes)
}

fn same_size((w, h): (f64, f64), (x, y): (f64, f64)) -> bool {
    let close = |a: f64, b: f64| (a - b).abs() <= 0.5;
    (close(w, x) && close(h, y)) || (close(w, y) && close(h, x))
}

fn read_pdf_text(pdf: &Path, work: &Path, count: usize) -> Result<Vec<String>> {
    let (contents, status) = capture(
        local_tools::command("pdftotext")
            .args(["-layout", "-enc", "UTF-8", "-eol", "unix"])
            .arg(pdf)
            .arg("-"),
        "Poppler (pdftotext)",
        work,
        MAX_TEXT,
    )?;
    ensure!(
        status.success(),
        "Cannot verify searchable text in this PDF"
    );
    let pages: Vec<_> = contents
        .split_terminator('\u{c}')
        .map(|s| s.trim().to_owned())
        .collect();
    ensure!(
        pages.len() == count,
        "Cannot verify searchable text on all {count} pages"
    );
    Ok(pages)
}

fn has_text(text: &str) -> bool {
    text.chars()
        .any(|c| !c.is_whitespace() && !c.is_control() && c != '\u{fffd}')
}

fn compare_text(before: &[String], after: &[String]) -> Result<OcrReport> {
    ensure!(before.len() == after.len(), "OCR page count changed");
    let mut report = OcrReport {
        total_pages: before.len(),
        recognized_pages: 0,
        skipped_text_pages: 0,
        empty_pages: 0,
        pages_without_text: Vec::new(),
    };
    for (index, (pre, post)) in before.iter().zip(after).enumerate() {
        if has_text(pre) {
            // The engine should copy pages with existing text untouched.
            ensure!(
                pre.split_whitespace().eq(post.split_whitespace()),
                "Existing selectable text changed on page {}; output not saved",
                index + 1
            );
            report.skipped_text_pages += 1;
        } else if has_text(post) {
            report.recognized_pages += 1;
        } else {
            report.empty_pages += 1;
            report.pages_without_text.push(index + 1);
        }
    }
    Ok(report)
}

fn check_ocr_status(status: ExitStatus) -> Result<()> {
    if status.success() {
        return Ok(());
    }
    match status.code() {
        Some(2) => bail!("OCRmyPDF cannot process this input PDF. Signed or damaged PDFs are not supported"),
        Some(3) => bail!("OCRmyPDF is missing a local dependency, such as Ghostscript or Tesseract"),
        Some(5) => bail!("OCRmyPDF could not read or write its temporary files"),
        Some(8) => bail!("Unlock the PDF before applying OCR"),
        Some(9) => bail!("OCRmyPDF could not configure the selected Tesseract language packs"),
        _ => bail!("OCRmyPDF did not produce a usable PDF ({status}). Check the installed OCR dependencies and the input"),
    }
}

fn publish(source: &Path, output: &Path) -> Result<()> {
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut staged = NamedTempFile::new_in(parent)
        .context("Cannot create a temporary file in the output folder")?;
    let input = File::open(source).context("OCR did not write its output")?;
    ensure!(
        io::copy(&mut input.take(MAX_OUTPUT + 1), &mut staged)? <= MAX_OUTPUT,
        "The searchable PDF would exceed 512 MiB"
    );
    staged.as_file().sync_all()?;
    staged
        .persist_noclobber(output)
        .context("Cannot save without overwriting an existing file")?;
    Ok(())
}

fn capture(
    command: &mut Command,
    tool: &str,
    work: &Path,
    max: u64,
) -> Result<(String, ExitStatus)> {
    let mut captured = NamedTempFile::new_in(work)?;
    let watched = captured.path().to_path_buf();
    let status = run(
        command,
        tool,
        work,
        Some((watched, captured.reopen()?, max)),
        Duration::from_secs(60),
    )?;
    let mut bytes = Vec::new();
    captured
        .as_file_mut()
        .take(max + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= max, "{tool} output exceeds its limit");
    Ok((String::from_utf8_lossy(&bytes).into_owned(), status))
}

fn run(
    command: &mut Command,
    tool: &str,
    work: &Path,
    output: Option<(PathBuf, File, u64)>,
    timeout: Duration,
) -> Result<ExitStatus> {
    command
        .current_dir(work)
        .env("LC_ALL", "C")
        .env("TMPDIR", work)
        .env("TMP", work)
        .env("TEMP", work)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    let watch = if let Some((watch, file, max)) = output {
        command.stdout(Stdio::from(file));
        Some((watch, max))
    } else {
        command.stdout(Stdio::null());
        None
    };
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("Cannot start {tool}. Install it and add it to PATH"))?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {}
            Err(error) => {
                stop_process_tree(&mut child);
                return Err(error).with_context(|| format!("Could not wait for {tool}"));
            }
        }
        if let Some((watch, max)) = &watch {
            if std::fs::metadata(watch).is_ok_and(|info| info.len() > *max) {
                stop_process_tree(&mut child);
                bail!("{tool} output exceeds its limit");
            }
        }
        if start.elapsed() >= timeout {
            stop_process_tree(&mut child);
            bail!("{tool} exceeded its time limit. Try a smaller PDF or a lower resolution");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn stop_process_tree(child: &mut Child) {
    #[cfg(unix)]
    let _ = Command::new("kill")
        .args(["-KILL", "--", &format!("-{}", child.id())])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    #[cfg(windows)]
    let _ = Command::new("taskkill")
        .args(["/T", "/F", "/PID", &child.id().to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::{dictionary, Document, Stream};

    #[test]
    fn distinguishes_partial_app_bundle_from_legacy_path_install() {
        assert!(missing_bundle_parts([false; 4], false, false).is_empty());
        assert!(missing_bundle_parts([true; 4], true, true).is_empty());
        assert_eq!(
            missing_bundle_parts([true, true, false, true], true, true),
            ["pdftoppm"]
        );
        assert_eq!(
            missing_bundle_parts([true; 4], true, false),
            ["tessdata/pdf.ttf"]
        );
        assert_eq!(
            missing_bundle_parts([true, false, true, false], false, false),
            ["pdftotext", "tesseract", "tessdata"]
        );
    }

    #[test]
    fn validates_local_language_identifiers_and_oversampling_limits() -> Result<()> {
        assert_eq!(validate_options(&OcrOptions::default())?, ["eng"]);
        for languages in ["--version", "../eng", "eng+eng", "eng+", "osd", "eng\nhin"] {
            assert!(validate_options(&OcrOptions {
                languages: languages.into(),
                ..OcrOptions::default()
            })
            .is_err());
        }
        assert_eq!(
            validate_options(&OcrOptions {
                languages: "eng+hin+script/Devanagari".into(),
                ..OcrOptions::default()
            })?,
            ["eng", "hin", "script/Devanagari"]
        );
        for dpi in [0, 199, 601, u32::MAX] {
            assert!(validate_options(&OcrOptions {
                dpi,
                ..OcrOptions::default()
            })
            .is_err());
        }
        Ok(())
    }

    #[test]
    fn reports_blank_or_unreadable_pages_without_claiming_all_are_searchable() -> Result<()> {
        let before = vec!["".into(), "Existing   text".into(), "\u{fffd}".into()];
        let after = vec!["Scanned text".into(), "Existing text".into(), "".into()];
        let report = compare_text(&before, &after)?;
        assert_eq!(report.total_pages, 3);
        assert_eq!(report.recognized_pages, 1);
        assert_eq!(report.skipped_text_pages, 1);
        assert_eq!(report.empty_pages, 1);
        assert_eq!(report.pages_without_text, [3]);
        assert!(compare_text(&before, &["".into(), "Lost text".into(), "".into()]).is_err());
        Ok(())
    }

    pub(super) fn demo_pdf() -> Document {
        let mut doc = Document::with_version("1.5");
        let parent = doc.new_object_id();
        let font = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica",
        });
        let sentence = "The Clerk reads local scanned documents reliably.";
        let mut content = String::new();
        for y in [550, 520, 490, 460, 430, 400] {
            content += &format!("BT /F1 18 Tf 44 {y} Td ({sentence}) Tj ET\n");
        }
        let content = doc.add_object(Stream::new(dictionary! {}, content.into_bytes()));
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => parent, "Contents" => content,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => font } },
        });
        doc.set_object(
            parent,
            dictionary! { "Type" => "Pages", "Count" => 1, "Kids" => vec![page.into()] },
        );
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => parent });
        doc.trailer.set("Root", catalog);
        doc
    }

    #[test]
    fn local_engine_adds_text_without_changing_visible_pixels_when_available() -> Result<()> {
        for (tool, revision) in [
            ("ocrmypdf", "--version"),
            ("tesseract", "--version"),
            ("pdfinfo", "-v"),
            ("pdftotext", "-v"),
            ("pdftoppm", "-v"),
        ] {
            if !Command::new(tool)
                .arg(revision)
                .output()
                .is_ok_and(|out| out.status.success())
            {
                return Ok(());
            }
        }
        let dir = tempdir()?;
        if !installed_languages(dir.path())?.contains("eng") {
            return Ok(());
        }
        let original = dir.path().join("digital.pdf");
        let image = dir.path().join("images");
        let scan = dir.path().join("scan.pdf");
        let output = dir.path().join("output.pdf");
        demo_pdf().save(&original)?;
        let images = crate::images::pdf_to_jpg(&original, &image, 300)?;
        crate::images::jpg_to_pdf(&images, &scan)?;
        assert!(!has_text(&read_pdf_text(&scan, dir.path(), 1)?[0]));
        let unchanged = dir.path().join("already-searchable.pdf");
        assert_eq!(
            searchable_pdf(&original, &unchanged, &OcrOptions::default())?.skipped_text_pages,
            1
        );
        assert_eq!(std::fs::read(&original)?, std::fs::read(&unchanged)?);
        let report = searchable_pdf(&scan, &output, &OcrOptions::default())?;
        assert_eq!(report.recognized_pages, 1);
        assert_eq!(report.empty_pages, 0);
        assert!(read_pdf_text(&output, dir.path(), 1)?[0]
            .contains("The Clerk reads local scanned documents reliably."));
        let rendered = |path: &Path| -> Result<Vec<u8>> {
            let pixels = local_tools::command("pdftoppm")
                .args(["-r", "72", "-singlefile"])
                .arg(path)
                .output()?;
            ensure!(
                pixels.status.success() && !pixels.stdout.is_empty(),
                "Cannot verify visible contents"
            );
            Ok(pixels.stdout)
        };
        assert_eq!(rendered(&scan)?, rendered(&output)?);
        assert!(searchable_pdf(&scan, &output, &OcrOptions::default()).is_err());
        Ok(())
    }
}

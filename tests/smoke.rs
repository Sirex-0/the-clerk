use std::{fs, path::Path, process::Command};

use lopdf::{dictionary, Document, Object, Stream};

fn fixture(path: &Path) {
    let mut pdf = Document::with_version("1.5");
    let pages = pdf.new_object_id();
    let catalog = pdf.new_object_id();
    let font = pdf.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica"
    });
    let mut kids = Vec::new();
    for text in ["First page", "Second page"] {
        let content = pdf.add_object(Stream::new(
            dictionary! {},
            format!("BT /F1 18 Tf 24 100 Td ({text}) Tj ET").into_bytes(),
        ));
        kids.push(Object::Reference(pdf.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages, "Contents" => content,
            "MediaBox" => vec![0.into(), 0.into(), 200.into(), 150.into()],
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => font } },
        })));
    }
    pdf.objects.insert(
        pages,
        Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => kids, "Count" => 2
        }),
    );
    pdf.objects.insert(
        catalog,
        Object::Dictionary(dictionary! { "Type" => "Catalog", "Pages" => pages }),
    );
    pdf.trailer.set("Root", catalog);
    pdf.save(path).unwrap();
}

fn clerk(args: &[&str]) {
    let result = Command::new(env!("CARGO_BIN_EXE_the-clerk"))
        .args(args)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
}

fn pages(path: &Path) -> usize {
    Document::load(path).unwrap().get_pages().len()
}

#[test]
fn local_cli_optimizes_extracts_rotates_and_merges() {
    let folder = tempfile::tempdir().unwrap();
    let input = folder.path().join("source.pdf");
    let optimized = folder.path().join("optimized.pdf");
    let extracted = folder.path().join("extracted.pdf");
    let rotated = folder.path().join("rotated.pdf");
    let merged = folder.path().join("merged.pdf");
    fixture(&input);
    let original = fs::read(&input).unwrap();
    let src = input.to_str().unwrap();
    let opt = optimized.to_str().unwrap();
    let one = extracted.to_str().unwrap();
    let rot = rotated.to_str().unwrap();
    clerk(&["optimize", src, opt]);
    clerk(&["select-pages", opt, one, "2"]);
    clerk(&["rotate", one, rot, "90"]);
    clerk(&["merge", merged.to_str().unwrap(), opt, rot]);
    assert_eq!(pages(&optimized), 2);
    assert_eq!(pages(&extracted), 1);
    assert_eq!(pages(&rotated), 1);
    assert_eq!(pages(&merged), 3);
    assert_eq!(fs::read(&input).unwrap(), original);
}

#[test]
fn local_cli_exports_images_office_and_html() {
    // These formats use system Poppler tools. The core editing test above
    // stays independent of external programs.
    for binary in ["pdftoppm", "pdfinfo", "pdftotext"] {
        if Command::new(binary).arg("-v").output().is_err() {
            eprintln!("skipping export smoke test: {binary} unavailable");
            return;
        }
    }
    let folder = tempfile::tempdir().unwrap();
    let input = folder.path().join("source.pdf");
    fixture(&input);
    let src = input.to_str().unwrap();
    let dir = folder.path().join("images");
    clerk(&["pdf-to-jpg", src, dir.to_str().unwrap(), "72"]);
    let mut pictures: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|item| item.unwrap().path())
        .collect();
    pictures.sort();
    assert_eq!(pictures.len(), 2);
    let output = folder.path().join("images.pdf");
    clerk(&[
        "jpg-to-pdf",
        output.to_str().unwrap(),
        pictures[0].to_str().unwrap(),
        pictures[1].to_str().unwrap(),
    ]);
    assert_eq!(pages(&output), 2);

    for (ext, entry) in [
        ("docx", "word/document.xml"),
        ("pptx", "ppt/presentation.xml"),
        ("xlsx", "xl/workbook.xml"),
    ] {
        let destination = folder.path().join(format!("result.{ext}"));
        clerk(&[&format!("pdf-to-{ext}"), src, destination.to_str().unwrap()]);
        let mut package = zip::ZipArchive::new(fs::File::open(&destination).unwrap()).unwrap();
        assert!(package.by_name("[Content_Types].xml").is_ok());
        assert!(package.by_name(entry).is_ok());
        drop(package);
        if ext == "xlsx" {
            let xlsx_pdf = folder.path().join("sheets.pdf");
            clerk(&[
                "office-to-pdf",
                destination.to_str().unwrap(),
                xlsx_pdf.to_str().unwrap(),
            ]);
            assert!(pages(&xlsx_pdf) >= 1);
        }
    }
    let html_path = folder.path().join("result.html");
    clerk(&["pdf-to-html", src, html_path.to_str().unwrap()]);
    assert!(fs::read_to_string(&html_path)
        .unwrap()
        .contains("First page"));
    let back_to_pdf = folder.path().join("text.pdf");
    clerk(&[
        "html-to-pdf",
        html_path.to_str().unwrap(),
        back_to_pdf.to_str().unwrap(),
    ]);
    assert!(pages(&back_to_pdf) >= 1);
}

#[test]
fn competing_cli_writers_leave_one_pdf_and_no_temporary_files() {
    let folder = tempfile::tempdir().unwrap();
    let input = folder.path().join("source.pdf");
    let output = folder.path().join("result.pdf");
    fixture(&input);
    let mut children: Vec<_> = (0..4)
        .map(|_| {
            Command::new(env!("CARGO_BIN_EXE_the-clerk"))
                .arg("optimize")
                .arg(&input)
                .arg(&output)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    let successes: usize = children
        .iter_mut()
        .map(|child| usize::from(child.wait().unwrap().success()))
        .sum();
    assert_eq!(successes, 1);
    assert_eq!(pages(&output), 2);
    assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 2);
}

#[test]
fn edits_existing_searchable_text_and_preserves_unselected_pages() {
    let folder = tempfile::tempdir().unwrap();
    let input = folder.path().join("before.pdf");
    let output = folder.path().join("after.pdf");
    fixture(&input);
    clerk(&[
        "replace-text",
        input.to_str().unwrap(),
        output.to_str().unwrap(),
        "First page",
        "Front page",
        "1",
    ]);
    let original = Document::load(&input)
        .unwrap()
        .extract_text(&[1, 2])
        .unwrap();
    let updated = Document::load(&output)
        .unwrap()
        .extract_text(&[1, 2])
        .unwrap();
    assert!(original.contains("First page"));
    assert!(updated.contains("Front page"));
    assert!(updated.contains("Second page"));
    assert!(!updated.contains("First page"));
}

#[test]
fn crops_numbers_and_watermarks_separate_copies() {
    let folder = tempfile::tempdir().unwrap();
    let input = folder.path().join("source.pdf");
    let cropped = folder.path().join("cropped.pdf");
    let numbered = folder.path().join("numbered.pdf");
    let marked = folder.path().join("marked.pdf");
    fixture(&input);
    clerk(&[
        "crop",
        input.to_str().unwrap(),
        cropped.to_str().unwrap(),
        "5",
        "8",
        "7",
        "6",
        "1",
    ]);
    clerk(&[
        "number-pages",
        cropped.to_str().unwrap(),
        numbered.to_str().unwrap(),
        "12",
    ]);
    clerk(&[
        "watermark",
        numbered.to_str().unwrap(),
        marked.to_str().unwrap(),
        "DRAFT",
    ]);
    let pdf = Document::load(marked).unwrap();
    let text = pdf.extract_text(&[1, 2]).unwrap();
    assert!(text.contains("First page"));
    assert!(text.contains("DRAFT"));
    assert!(text.contains("12"));
    assert!(text.contains("13"));
    assert_eq!(pages(&input), 2);
}

#[test]
fn visual_compare_and_flattened_redaction_from_cli() {
    for binary in ["pdftoppm", "pdfinfo"] {
        if Command::new(binary).arg("-v").output().is_err() {
            return;
        }
    }
    let folder = tempfile::tempdir().unwrap();
    let input = folder.path().join("source.pdf");
    let redacted = folder.path().join("redacted.pdf");
    let report = folder.path().join("report.html");
    fixture(&input);
    clerk(&[
        "redact",
        input.to_str().unwrap(),
        redacted.to_str().unwrap(),
        "15",
        "25",
        "110",
        "45",
        "144",
        "1",
    ]);
    assert_eq!(pages(&redacted), 2);
    let pdf = Document::load(&redacted).unwrap();
    // Text cannot be retrieved from either page of the new, image-only file.
    let text = pdf.extract_text(&[1, 2]).unwrap_or_default();
    assert!(!text.contains("First page") && !text.contains("Second page"));
    clerk(&[
        "compare",
        input.to_str().unwrap(),
        redacted.to_str().unwrap(),
        report.to_str().unwrap(),
    ]);
    let html = fs::read_to_string(report).unwrap();
    assert!(html.to_ascii_lowercase().contains("<html"));
}

#[test]
fn protects_and_unlocks_pdf_without_command_line_passwords() {
    use std::io::Write;
    use std::process::Stdio;
    let folder = tempfile::tempdir().unwrap();
    let input = folder.path().join("source.pdf");
    let protected = folder.path().join("protected.pdf");
    let unlocked = folder.path().join("unlocked.pdf");
    fixture(&input);
    let via_stdin = |args: &[&str], secret: &[u8]| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_the-clerk"))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(secret).unwrap();
        child.wait_with_output().unwrap()
    };
    let protective = via_stdin(
        &[
            "protect",
            input.to_str().unwrap(),
            protected.to_str().unwrap(),
        ],
        b"sample-test-pass\nsample-owner-pass\n",
    );
    assert!(
        protective.status.success(),
        "{}",
        String::from_utf8_lossy(&protective.stderr)
    );
    let rejected = via_stdin(
        &[
            "unlock",
            protected.to_str().unwrap(),
            unlocked.to_str().unwrap(),
        ],
        b"not-the-password\n",
    );
    assert!(!rejected.status.success());
    assert!(!unlocked.exists());
    let recovery = via_stdin(
        &[
            "unlock",
            protected.to_str().unwrap(),
            unlocked.to_str().unwrap(),
        ],
        b"sample-test-pass\n",
    );
    assert!(
        recovery.status.success(),
        "{}",
        String::from_utf8_lossy(&recovery.stderr)
    );
    assert_eq!(
        Document::load(unlocked)
            .unwrap()
            .extract_text(&[1])
            .unwrap()
            .trim(),
        "First page"
    );
}

#[test]
fn typed_signature_defaults_to_first_page() {
    let folder = tempfile::tempdir().unwrap();
    let input = folder.path().join("source.pdf");
    let result = folder.path().join("signed-copy.pdf");
    fixture(&input);
    clerk(&[
        "stamp-signature",
        input.to_str().unwrap(),
        result.to_str().unwrap(),
        "Example Name",
    ]);
    let pdf = Document::load(result).unwrap();
    assert!(pdf.extract_text(&[1]).unwrap().contains("Example Name"));
    assert!(!pdf.extract_text(&[2]).unwrap().contains("Example Name"));
}

#[test]
fn image_tools_resize_convert_and_keep_the_output_under_a_hard_cap() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.png");
    let fit = dir.path().join("fit.png");
    let converted = dir.path().join("photo.webp");
    let compressed = dir.path().join("small.jpg");
    let mut pixels = image::RgbImage::new(160, 120);
    for (x, y, p) in pixels.enumerate_pixels_mut() {
        *p = image::Rgb([(x * 7 + y * 3) as u8, (x * y + 63) as u8, (y * 11) as u8]);
    }
    pixels.save(&source).unwrap();
    let original = fs::read(&source).unwrap();
    clerk(&[
        "resize-image",
        source.to_str().unwrap(),
        fit.to_str().unwrap(),
        "80",
        "80",
        "fit",
    ]);
    let resized = image::image_dimensions(fit).unwrap();
    assert_eq!(resized, (80, 60));
    clerk(&[
        "convert-image",
        source.to_str().unwrap(),
        converted.to_str().unwrap(),
        "webp",
    ]);
    assert_eq!(image::image_dimensions(converted).unwrap(), (160, 120));
    clerk(&[
        "compress-image",
        source.to_str().unwrap(),
        compressed.to_str().unwrap(),
        "4.125",
        "resize",
    ]);
    assert!(fs::metadata(compressed).unwrap().len() <= 4125);
    assert_eq!(fs::read(source).unwrap(), original);
}

#[test]
fn image_background_removal_produces_real_transparency() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("simple.png");
    let output = dir.path().join("transparent.png");
    let mut pixels = image::RgbaImage::from_pixel(60, 40, image::Rgba([251, 250, 249, 255]));
    for x in 12..48 {
        for y in 8..32 {
            pixels.put_pixel(x, y, image::Rgba([47, 63, 92, 255]));
        }
    }
    pixels.save(&input).unwrap();
    clerk(&[
        "remove-background",
        input.to_str().unwrap(),
        output.to_str().unwrap(),
        "20",
        "#fbfaf9",
    ]);
    let result = image::open(output).unwrap().to_rgba8();
    assert_eq!(result.get_pixel(0, 0).0[3], 0);
    assert_eq!(result.get_pixel(30, 20).0, [47, 63, 92, 255]);
}

#[test]
fn preset_exports_are_strictly_below_the_displayed_limits() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.png");
    let photo = dir.path().join("photo.jpg");
    let image = dir.path().join("small.webp");
    let mut pixels = image::RgbaImage::new(320, 240);
    for (x, y, pixel) in pixels.enumerate_pixels_mut() {
        *pixel = image::Rgba([
            (x * 7 + y * 3) as u8,
            (x * y + 63) as u8,
            (y * 11) as u8,
            if x < 40 { 0 } else { 255 },
        ]);
    }
    pixels.save(&source).unwrap();
    clerk(&[
        "image-preset",
        source.to_str().unwrap(),
        photo.to_str().unwrap(),
        "photo50",
    ]);
    clerk(&[
        "image-preset",
        source.to_str().unwrap(),
        image.to_str().unwrap(),
        "image20",
    ]);
    assert!(fs::metadata(&photo).unwrap().len() < 50_000);
    assert!(fs::metadata(&image).unwrap().len() < 20_000);
    assert_eq!(
        image::open(image).unwrap().to_rgba8().get_pixel(0, 0).0[3],
        0
    );
}

#[test]
fn ocr_makes_an_image_only_page_searchable_when_tools_are_installed() {
    for (program, arg) in [
        ("ocrmypdf", "--version"),
        ("tesseract", "--version"),
        ("pdftotext", "-v"),
        ("pdftoppm", "-v"),
        ("pdfinfo", "-v"),
    ] {
        if Command::new(program).arg(arg).output().is_err() {
            return;
        }
    }
    let langs = Command::new("tesseract")
        .arg("--list-langs")
        .output()
        .unwrap();
    if !String::from_utf8_lossy(&langs.stdout)
        .lines()
        .any(|l| l.trim() == "eng")
    {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("source.pdf");
    let rendered = dir.path().join("rendered");
    let scanned = dir.path().join("scan.pdf");
    let searchable = dir.path().join("searchable.pdf");
    fixture(&original);
    clerk(&[
        "pdf-to-jpg",
        original.to_str().unwrap(),
        rendered.to_str().unwrap(),
        "300",
    ]);
    let mut pictures: Vec<_> = fs::read_dir(&rendered)
        .unwrap()
        .map(|p| p.unwrap().path())
        .collect();
    pictures.sort();
    clerk(&[
        "jpg-to-pdf",
        scanned.to_str().unwrap(),
        pictures[0].to_str().unwrap(),
    ]);
    let extract = |file: &Path| {
        let out = Command::new("pdftotext")
            .arg(file)
            .arg("-")
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    assert!(extract(&scanned).trim().is_empty());
    clerk(&[
        "ocr",
        scanned.to_str().unwrap(),
        searchable.to_str().unwrap(),
        "eng",
        "300",
    ]);
    assert_eq!(pages(&searchable), 1);
    assert!(extract(&searchable).to_lowercase().contains("first page"));
}

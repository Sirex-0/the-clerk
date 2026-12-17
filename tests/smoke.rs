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

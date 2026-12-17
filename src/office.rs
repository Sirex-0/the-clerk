//! Local PDF ↔ Office conversions. DOCX and XLSX extract selectable text;
//! PPTX preserves appearance as a full-page image, not editable slide objects.

use anyhow::{bail, ensure, Context, Result};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::{tempdir, NamedTempFile};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

const XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#;
const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const SHEET: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const PPT: &str = "http://schemas.openxmlformats.org/presentationml/2006/main";
const DRAW: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";

fn staged_output(output: &Path) -> Result<NamedTempFile> {
    ensure!(
        !output.try_exists()?,
        "Output already exists: {}",
        output.display()
    );
    let dir = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    NamedTempFile::new_in(dir).with_context(|| format!("Cannot create output in {}", dir.display()))
}

fn publish(file: NamedTempFile, output: &Path) -> Result<()> {
    file.as_file().sync_all()?;
    file.persist_noclobber(output).with_context(|| {
        format!(
            "Could not save {} without overwriting an existing file",
            output.display()
        )
    })?;
    Ok(())
}

/// Only fixed-format paths and relationship names belong in package metadata.
/// User text is encoded separately in the content parts.
struct Package {
    zip: ZipWriter<NamedTempFile>,
    types: String,
}

impl Package {
    fn new(file: NamedTempFile, root: &str) -> Result<Self> {
        let mut package = Self {
            zip: ZipWriter::new(file),
            types: String::from(concat!(
                r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">"#,
                r#"<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>"#,
                r#"<Default Extension="xml" ContentType="application/xml"/>"#,
            )),
        };
        package.rels("_rels/.rels", &[("officeDocument", root)])?;
        Ok(package)
    }

    fn xml(&mut self, name: &str, body: &str) -> Result<()> {
        self.zip.start_file(
            name,
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
        )?;
        self.zip.write_all(XML.as_bytes())?;
        self.zip.write_all(body.as_bytes())?;
        Ok(())
    }

    fn part(&mut self, name: &str, kind: &str, body: &str) -> Result<()> {
        write!(
            self.types,
            r#"<Override PartName="/{name}" ContentType="application/vnd.openxmlformats-officedocument.{kind}+xml"/>"#
        )?;
        self.xml(name, body)
    }

    fn rels(&mut self, name: &str, links: &[(&str, impl AsRef<str>)]) -> Result<()> {
        let mut body = String::from(
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
        );
        for (i, (kind, target)) in links.iter().enumerate() {
            write!(
                body,
                r#"<Relationship Id="rId{}" Type="{REL}/{kind}" Target="{}"/>"#,
                i + 1,
                target.as_ref()
            )?;
        }
        body.push_str("</Relationships>");
        self.xml(name, &body)
    }

    fn finish(mut self, output: &Path) -> Result<()> {
        let mut types = std::mem::take(&mut self.types);
        types.push_str("</Types>");
        self.xml("[Content_Types].xml", &types)?;
        publish(self.zip.finish()?, output)
    }
}

// Escape text nodes, including control characters forbidden by XML 1.0.
fn escaped(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\t' | '\n' | '\r' => out.push(c),
            '\0'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => out.push('\u{fffd}'),
            _ => out.push(c),
        }
    }
    out
}

fn run_converter(command: &mut Command, tool: &str) -> Result<()> {
    // Converters must not wait for a password or an interactive user profile.
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("Could not start {tool}. Is it installed and on PATH?"))?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(
                status.success(),
                "{tool} failed ({status}). Check that the input is valid and unlocked"
            );
            return Ok(());
        }
        if start.elapsed() >= Duration::from_secs(180) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{tool} timed out after 3 minutes");
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

fn extract(input: &Path) -> Result<String> {
    ensure!(input.is_file(), "Cannot read PDF: {}", input.display());
    let dir = tempdir()?;
    let path = dir.path().join("text.txt");
    run_converter(
        crate::local_tools::command("pdftotext")
            .args(["-layout", "-enc", "UTF-8", "-eol", "unix"])
            .arg(std::path::absolute(input)?)
            .arg(&path),
        "Poppler (pdftotext)",
    )?;
    ensure!(
        fs::metadata(&path)?.len() <= 16 * 1024 * 1024,
        "Extracted text exceeds 16 MiB. Split this PDF into smaller parts first"
    );
    let text = fs::read_to_string(path)?;
    ensure!(
        !text.trim().is_empty(),
        "No selectable text found. Run OCR first, or export as image slides"
    );
    Ok(text)
}

fn pages(text: &str) -> Result<Vec<&str>> {
    // Poppler terminates even the last page with FF. Remove exactly one
    // delimiter, preserving blank pages in the middle and at the end.
    let source = text.strip_suffix('\u{c}').unwrap_or(text);
    ensure!(
        source.bytes().filter(|b| *b == 12).count() < 2000,
        "Split this PDF into parts of at most 2,000 pages"
    );
    ensure!(
        source.lines().count() <= 250_000,
        "Too many lines of text. Split this PDF first"
    );
    Ok(source.split('\u{c}').collect())
}

/// Best-effort editable text. Font styling and graphics are not reconstructed.
pub fn pdf_to_docx(input: &Path, output: &Path) -> Result<()> {
    let package = Package::new(staged_output(output)?, "word/document.xml")?;
    write_docx(package, output, &pages(&extract(input)?)?)
}

fn write_docx(mut package: Package, output: &Path, pages: &[&str]) -> Result<()> {
    let mut body = String::from(
        r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>"#,
    );
    for (index, page) in pages.iter().enumerate() {
        let mut lines = page.trim_end_matches('\n').split('\n');
        // Shrink long lines proportionally for a monospaced A4 text box.
        let width = lines
            .clone()
            .map(|s| s.chars().count())
            .max()
            .unwrap_or(1)
            .max(1);
        let font = (1700 / width).clamp(12, 20);
        for (number, line) in lines.by_ref().enumerate() {
            body.push_str("<w:p><w:pPr>");
            if index > 0 && number == 0 {
                body.push_str("<w:pageBreakBefore/>");
            }
            write!(
                body,
                r#"<w:spacing w:before="0" w:after="0" w:line="240" w:lineRule="auto"/></w:pPr><w:r><w:rPr><w:rFonts w:ascii="Courier New" w:hAnsi="Courier New"/><w:sz w:val="{font}"/></w:rPr><w:t xml:space="preserve">{}</w:t></w:r></w:p>"#,
                escaped(line)
            )?;
        }
    }
    body.push_str(r#"<w:sectPr><w:pgSz w:w="11906" w:h="16838"/><w:pgMar w:top="720" w:right="720" w:bottom="720" w:left="720" w:header="360" w:footer="360" w:gutter="0"/></w:sectPr></w:body></w:document>"#);
    package.part("word/document.xml", "wordprocessingml.document.main", &body)?;
    package.finish(output)
}

/// A sheet per PDF page. Wide gaps in the text layer suggest cell boundaries;
/// mixed layouts, merged cells and right alignment may need manual cleanup.
pub fn pdf_to_xlsx(input: &Path, output: &Path) -> Result<()> {
    let package = Package::new(staged_output(output)?, "xl/workbook.xml")?;
    write_xlsx(package, output, &pages(&extract(input)?)?)
}

fn write_xlsx(mut package: Package, output: &Path, pages: &[&str]) -> Result<()> {
    let mut workbook = format!(r#"<workbook xmlns="{SHEET}" xmlns:r="{REL}"><sheets>"#);
    let mut links = Vec::new();
    for (i, page) in pages.iter().enumerate() {
        let n = i + 1;
        let path = format!("worksheets/sheet{n}.xml");
        package.part(
            &format!("xl/{path}"),
            "spreadsheetml.worksheet",
            &worksheet(page)?,
        )?;
        links.push(("worksheet", path));
        write!(
            workbook,
            r#"<sheet name="Page {n}" sheetId="{n}" r:id="rId{n}"/>"#
        )?;
    }
    workbook.push_str("</sheets></workbook>");
    package.part("xl/workbook.xml", "spreadsheetml.sheet.main", &workbook)?;
    package.rels("xl/_rels/workbook.xml.rels", &links)?;
    package.finish(output)
}

// Return character offsets, not byte positions: UTF-8 labels should not
// shift every column that follows them.
fn fields(line: &str) -> Vec<(usize, &str)> {
    let mut fields = Vec::new();
    let mut start = None;
    let mut end = 0;
    let mut gap = 0;
    for (column, (byte, c)) in line.char_indices().enumerate() {
        if c.is_whitespace() {
            gap += if c == '\t' { 2 } else { 1 };
        } else {
            if gap >= 2 {
                if let Some((pos, first)) = start.take() {
                    fields.push((pos, &line[first..end]));
                }
            }
            start.get_or_insert((column, byte));
            end = byte + c.len_utf8();
            gap = 0;
        }
    }
    if let Some((pos, first)) = start {
        fields.push((pos, &line[first..end]));
    }
    fields
}

fn column_name(mut index: usize) -> String {
    let mut name = String::new();
    loop {
        name.insert(0, (b'A' + (index % 26) as u8) as char);
        if index < 26 {
            return name;
        }
        index = index / 26 - 1;
    }
}

fn plain_number(value: &str) -> bool {
    let bare = value.strip_prefix('-').unwrap_or(value);
    let integer = match bare.split_once('.') {
        Some((left, right)) if !right.is_empty() && right.bytes().all(|b| b.is_ascii_digit()) => {
            left
        }
        Some(_) => return false,
        None => bare,
    };
    !integer.is_empty()
        && integer.bytes().all(|b| b.is_ascii_digit())
        && (integer == "0" || !integer.starts_with('0'))
        && bare.bytes().filter(u8::is_ascii_digit).count() <= 15
}

fn worksheet(page: &str) -> Result<String> {
    let mut rows = Vec::new();
    let mut anchors = Vec::new();
    let mut total = 0;
    for line in page.lines().filter(|line| !line.trim().is_empty()) {
        let cells = fields(line);
        total += cells.len();
        ensure!(
            cells.len() <= 16_384 && total <= 500_000,
            "Too many cells on one PDF page"
        );
        if cells.len() > anchors.len() {
            anchors = cells.iter().map(|&(pos, _)| pos).collect();
        }
        rows.push(cells);
    }
    let mut widths = vec![10; anchors.len()];
    let mut sheet = String::new();
    for (row, cells) in rows.iter().enumerate() {
        let r = row + 1;
        write!(sheet, r#"<row r="{r}">"#)?;
        let mut col = 0;
        for (i, &(offset, cell)) in cells.iter().enumerate() {
            // Keep an empty column in sparse rows when the next value
            // starts at a later column's usual position.
            let last = anchors.len() - (cells.len() - i);
            while col < last && offset >= anchors[col + 1] {
                col += 1;
            }
            ensure!(
                cell.encode_utf16().count() <= 32_767,
                "Cell text exceeds Excel's limit of 32,767 characters"
            );
            widths[col] = widths[col].max((cell.chars().count() + 2).min(72));
            let name = column_name(col);
            if plain_number(cell) {
                write!(sheet, r#"<c r="{name}{r}" t="n"><v>{cell}</v></c>"#)?;
            } else {
                // Always use explicit inline strings. A value such as '=1+1'
                // stays literal and cannot turn into a spreadsheet formula.
                write!(
                    sheet,
                    r#"<c r="{name}{r}" t="inlineStr"><is><t xml:space="preserve">{}</t></is></c>"#,
                    escaped(cell)
                )?;
            }
            col += 1;
        }
        sheet.push_str("</row>");
    }
    let mut xml = format!(r#"<worksheet xmlns="{SHEET}">"#);
    if !widths.is_empty() {
        xml.push_str("<cols>");
        for (index, width) in widths.iter().enumerate() {
            let n = index + 1;
            write!(
                xml,
                r#"<col min="{n}" max="{n}" width="{width}" customWidth="1"/>"#
            )?;
        }
        xml.push_str("</cols>");
    }
    write!(xml, "<sheetData>{sheet}</sheetData></worksheet>")?;
    Ok(xml)
}

/// A picture on each slide preserves the appearance of scans and diagrams.
pub fn pdf_to_pptx(input: &Path, output: &Path) -> Result<()> {
    let package = Package::new(staged_output(output)?, "ppt/presentation.xml")?;
    let dir = tempdir()?;
    let images = crate::images::pdf_to_jpg(input, &dir.path().join("slides"), 144)?;
    write_pptx(package, output, &images)
}

fn write_pptx(mut package: Package, output: &Path, files: &[PathBuf]) -> Result<()> {
    let first = files.first().context("No PDF pages available to render")?;
    let (w, h) = image::image_dimensions(first)?;
    // 914,400 EMU per inch. PowerPoint uses one size for the whole deck.
    let size = fit((w, h), (12 * 914_400, 12 * 914_400))?;
    let (cx, cy) = (size.0.max(914_400), size.1.max(914_400));
    package
        .types
        .push_str(r#"<Default Extension="jpg" ContentType="image/jpeg"/>"#);
    slide_template(&mut package)?;
    let mut presentation = format!(
        r#"<p:presentation xmlns:p="{PPT}" xmlns:r="{REL}"><p:sldMasterIdLst><p:sldMasterId id="2147483648" r:id="rId1"/></p:sldMasterIdLst><p:sldIdLst>"#
    );
    let mut links = vec![("slideMaster", String::from("slideMasters/slideMaster1.xml"))];
    for (index, file) in files.iter().enumerate() {
        let n = index + 1;
        let (width, height) = fit(image::image_dimensions(file)?, (cx, cy))?;
        let (x, y) = ((cx - width) / 2, (cy - height) / 2);
        package.zip.start_file(
            format!("ppt/media/page{n}.jpg"),
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
        )?;
        io::copy(&mut File::open(file)?, &mut package.zip)?;
        let slide = format!(
            r#"<p:sld xmlns:p="{PPT}" xmlns:a="{DRAW}" xmlns:r="{REL}">
<p:cSld><p:spTree>{GROUP}
<p:pic><p:nvPicPr><p:cNvPr id="2" name="PDF page {n}"/><p:cNvPicPr><a:picLocks noChangeAspect="1"/></p:cNvPicPr><p:nvPr/></p:nvPicPr>
<p:blipFill><a:blip r:embed="rId2"/><a:stretch><a:fillRect/></a:stretch></p:blipFill>
<p:spPr><a:xfrm><a:off x="{x}" y="{y}"/><a:ext cx="{width}" cy="{height}"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></p:spPr>
</p:pic></p:spTree></p:cSld><p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr></p:sld>"#
        );
        package.part(
            &format!("ppt/slides/slide{n}.xml"),
            "presentationml.slide",
            &slide,
        )?;
        package.rels(
            &format!("ppt/slides/_rels/slide{n}.xml.rels"),
            &[
                ("slideLayout", "../slideLayouts/slideLayout1.xml"),
                ("image", &format!("../media/page{n}.jpg")),
            ],
        )?;
        links.push(("slide", format!("slides/slide{n}.xml")));
        write!(
            presentation,
            r#"<p:sldId id="{}" r:id="rId{}"/>"#,
            index + 256,
            n + 1
        )?;
    }
    write!(
        presentation,
        r#"</p:sldIdLst><p:sldSz cx="{cx}" cy="{cy}"/><p:notesSz cx="6858000" cy="9144000"/></p:presentation>"#
    )?;
    package.part(
        "ppt/presentation.xml",
        "presentationml.presentation.main",
        &presentation,
    )?;
    package.rels("ppt/_rels/presentation.xml.rels", &links)?;
    package.finish(output)
}

fn fit((width, height): (u32, u32), (cx, cy): (u64, u64)) -> Result<(u64, u64)> {
    ensure!(
        width > 0 && height > 0,
        "Cannot render an empty slide image"
    );
    let (w, h) = (u64::from(width), u64::from(height));
    Ok((cx.min(cy * w / h).max(1), cy.min(cx * h / w).max(1)))
}

const GROUP: &str =
    r#"<p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/>"#;

// A real slide master, blank layout and theme make the file usable in
// presentation editors even if the recipient inserts additional slides.
fn slide_template(package: &mut Package) -> Result<()> {
    let master = format!(
        r#"<p:sldMaster xmlns:p="{PPT}" xmlns:a="{DRAW}" xmlns:r="{REL}">
<p:cSld><p:bg><p:bgPr><a:solidFill><a:srgbClr val="FFFFFF"/></a:solidFill></p:bgPr></p:bg><p:spTree>{GROUP}</p:spTree></p:cSld>
<p:clrMap bg1="lt1" tx1="dk1" bg2="lt2" tx2="dk2" accent1="accent1" accent2="accent2" accent3="accent3" accent4="accent4" accent5="accent5" accent6="accent6" hlink="hlink" folHlink="folHlink"/>
<p:sldLayoutIdLst><p:sldLayoutId id="2147483649" r:id="rId1"/></p:sldLayoutIdLst></p:sldMaster>"#
    );
    package.part(
        "ppt/slideMasters/slideMaster1.xml",
        "presentationml.slideMaster",
        &master,
    )?;
    package.rels(
        "ppt/slideMasters/_rels/slideMaster1.xml.rels",
        &[
            ("slideLayout", "../slideLayouts/slideLayout1.xml"),
            ("theme", "../theme/theme1.xml"),
        ],
    )?;
    let layout = format!(
        r#"<p:sldLayout xmlns:p="{PPT}" xmlns:a="{DRAW}" type="blank" preserve="1">
<p:cSld name="Blank"><p:spTree>{GROUP}</p:spTree></p:cSld><p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr></p:sldLayout>"#
    );
    package.part(
        "ppt/slideLayouts/slideLayout1.xml",
        "presentationml.slideLayout",
        &layout,
    )?;
    package.rels(
        "ppt/slideLayouts/_rels/slideLayout1.xml.rels",
        &[("slideMaster", "../slideMasters/slideMaster1.xml")],
    )?;
    let fill = r#"<a:solidFill><a:schemeClr val="phClr"/></a:solidFill>"#;
    let font = r#"<a:latin typeface="Arial"/><a:ea typeface=""/><a:cs typeface=""/>"#;
    let theme = format!(
        r#"<a:theme xmlns:a="{DRAW}" name="The Clerk"><a:themeElements>
<a:clrScheme name="Paper">
<a:dk1><a:srgbClr val="14141A"/></a:dk1><a:lt1><a:srgbClr val="FFFFFF"/></a:lt1>
<a:dk2><a:srgbClr val="353442"/></a:dk2><a:lt2><a:srgbClr val="EFEDF4"/></a:lt2>
<a:accent1><a:srgbClr val="5B4B8A"/></a:accent1><a:accent2><a:srgbClr val="C96F4F"/></a:accent2>
<a:accent3><a:srgbClr val="217765"/></a:accent3><a:accent4><a:srgbClr val="395D96"/></a:accent4>
<a:accent5><a:srgbClr val="91612C"/></a:accent5><a:accent6><a:srgbClr val="5994B4"/></a:accent6>
<a:hlink><a:srgbClr val="2248AE"/></a:hlink><a:folHlink><a:srgbClr val="5B4B8A"/></a:folHlink></a:clrScheme>
<a:fontScheme name="Sans"><a:majorFont>{font}</a:majorFont><a:minorFont>{font}</a:minorFont></a:fontScheme>
<a:fmtScheme name="Paper"><a:fillStyleLst>{fill}{fill}{fill}</a:fillStyleLst>
<a:lnStyleLst><a:ln w="6350">{fill}</a:ln><a:ln w="12700">{fill}</a:ln><a:ln w="19050">{fill}</a:ln></a:lnStyleLst>
<a:effectStyleLst><a:effectStyle><a:effectLst/></a:effectStyle><a:effectStyle><a:effectLst/></a:effectStyle><a:effectStyle><a:effectLst/></a:effectStyle></a:effectStyleLst>
<a:bgFillStyleLst>{fill}{fill}{fill}</a:bgFillStyleLst></a:fmtScheme></a:themeElements></a:theme>"#
    );
    package.part("ppt/theme/theme1.xml", "theme", &theme)
}

/// Convert a trusted, non-macro OOXML document. Spreadsheets use the local
/// text typesetter. For Word and PowerPoint, a private LibreOffice profile
/// avoids reusing a running GUI session; it is not a sandbox.
pub fn office_to_pdf(input: &Path, output: &Path) -> Result<()> {
    let extension = input
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let root = match extension.as_str() {
        "docx" => "word/document.xml",
        "xlsx" => "xl/workbook.xml",
        "pptx" => "ppt/presentation.xml",
        _ => bail!("Choose a .docx, .xlsx or .pptx file"),
    };
    ensure!(
        input.is_file(),
        "Cannot read Office document: {}",
        input.display()
    );
    let dir = tempdir()?;
    let work = std::path::absolute(dir.path())?;
    let source = work.join(format!("source.{extension}"));
    fs::copy(input, &source).context("Could not stage the Office document")?;
    check_ooxml(&source, root)?;
    if extension == "xlsx" {
        return spreadsheet_pdf(&source, &work.join("table.html"), output);
    }
    let mut result = staged_output(output)?;
    let profile = work.join("profile");
    fs::create_dir_all(profile.join("user"))?;
    fs::write(profile.join("user/registrymodifications.xcu"), PROFILE)?;
    run_converter(
        Command::new(soffice())
            .arg(format!("-env:UserInstallation={}", profile_url(&profile)?))
            .args([
                "--headless",
                "--nologo",
                "--norestore",
                "--nodefault",
                "--convert-to",
                "pdf",
                "--outdir",
            ])
            .arg(&work)
            .arg(&source),
        "LibreOffice (soffice)",
    )?;
    // LibreOffice can return a successful status without producing a file.
    let mut pdf = File::open(work.join("source.pdf")).context(
        "LibreOffice did not create a PDF. Check the document and its password protection",
    )?;
    let mut header = [0; 5];
    pdf.read_exact(&mut header)?;
    ensure!(&header == b"%PDF-", "LibreOffice did not produce a PDF");
    pdf.rewind()?;
    io::copy(&mut pdf, &mut result)?;
    publish(result, output)
}

// Read sparse cells rather than allocating each sheet's entire bounding
// rectangle. Cells are data, not markup: never evaluate formulas or links.
// Includes cached formula values, not charts, print layout or cell styles.
fn spreadsheet_pdf(source: &Path, html: &Path, output: &Path) -> Result<()> {
    use calamine::{open_workbook, Data, Reader, SheetType, SheetVisible, Xlsx};

    let mut book: Xlsx<_> = open_workbook(source).context("Cannot read XLSX workbook")?;
    let mut body = String::new();
    let mut count = 0_usize;
    for sheet in book.sheets_metadata().to_vec() {
        if sheet.visible != SheetVisible::Visible || sheet.typ != SheetType::WorkSheet {
            continue;
        }
        write!(
            body,
            r#"<section data-clerk-page=""><h2>{}</h2><pre>"#,
            escaped(&sheet.name)
        )?;
        let mut reader = book.worksheet_cells_reader(&sheet.name)?;
        let mut row = None;
        while let Some(cell) = reader.next_cell()? {
            count += 1;
            ensure!(
                count <= 250_000,
                "Workbook exceeds the 250,000 cell export limit"
            );
            let value = Data::from(cell.get_value().clone()).to_string();
            if value.is_empty() {
                continue;
            }
            let (r, c) = cell.get_position();
            ensure!(r < 1_048_576 && c < 16_384, "Invalid Excel cell address");
            if row != Some(r) {
                if row.is_some() {
                    body.push('\n');
                }
                write!(body, "{:>4}  ", r + 1)?;
                row = Some(r);
            } else {
                body.push_str("   |   ");
            }
            write!(body, "{}: {}", column_name(c as usize), escaped(&value))?;
            ensure!(body.len() <= 8 * 1024 * 1024, "Workbook text exceeds 8 MiB");
        }
        body.push_str("</pre></section>");
    }
    ensure!(!body.is_empty(), "Workbook has no visible worksheets");
    fs::write(html, body)?;
    crate::html::html_to_pdf(html, output)
}

fn check_ooxml(path: &Path, root: &str) -> Result<()> {
    let mut zip = ZipArchive::new(File::open(path)?)
        .context("Expected a valid, unencrypted DOCX, XLSX or PPTX document")?;
    ensure!(zip.len() <= 50_000, "Too many entries in Office document");
    zip.by_name(root)
        .context("Office document does not match its extension")?;
    let mut size = 0_u64;
    for i in 0..zip.len() {
        let file = zip.by_index_raw(i)?;
        let name = file.name().to_ascii_lowercase();
        ensure!(
            !name.ends_with("vbaproject.bin") && !name.contains("/activex/"),
            "Macro and ActiveX documents are not supported"
        );
        size = size.saturating_add(file.size());
        let limit = if root == "xl/workbook.xml" { 64 } else { 1024 };
        ensure!(
            size <= limit * 1024 * 1024,
            "Unpacked Office document exceeds {limit} MiB"
        );
    }
    let mut types = zip
        .by_name("[Content_Types].xml")
        .context("Missing Office content types")?;
    ensure!(types.size() <= 4 * 1024 * 1024, "Oversized Office metadata");
    let mut contents = String::new();
    types.read_to_string(&mut contents)?;
    ensure!(
        !contents.to_ascii_lowercase().contains("macroenabled"),
        "Macro-enabled Office documents are not supported"
    );
    Ok(())
}

const PROFILE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<oor:items xmlns:oor="http://openoffice.org/2001/registry">
<item oor:path="/org.openoffice.Office.Common/Security/Scripting">
<prop oor:name="DisableMacrosExecution" oor:op="fuse"><value>true</value></prop>
<prop oor:name="BlockUntrustedRefererLinks" oor:op="fuse"><value>true</value></prop>
</item></oor:items>"#;

fn soffice() -> PathBuf {
    #[cfg(windows)]
    for key in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(base) = std::env::var_os(key) {
            let binary = PathBuf::from(base).join("LibreOffice/program/soffice.com");
            if binary.is_file() {
                return binary;
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let binary = Path::new("/Applications/LibreOffice.app/Contents/MacOS/soffice");
        if binary.is_file() {
            return binary.to_path_buf();
        }
    }
    PathBuf::from("soffice")
}

fn profile_url(path: &Path) -> Result<String> {
    let name = path
        .to_str()
        .context("Temporary path must be valid Unicode")?;
    #[cfg(windows)]
    let name = name.trim_start_matches(r"\\?\").replace('\\', "/");
    let mut url = String::from("file://");
    if !name.starts_with('/') {
        url.push('/');
    }
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b':' | b'.' | b'_' | b'-' | b'~') {
            url.push(char::from(b));
        } else {
            write!(url, "%{b:02X}")?;
        }
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_part(path: &Path, name: &str) -> Result<String> {
        let mut zip = ZipArchive::new(File::open(path)?)?;
        let mut text = String::new();
        zip.by_name(name)?.read_to_string(&mut text)?;
        Ok(text)
    }

    #[test]
    fn docx_preserves_blank_pages_and_escapes_text() -> Result<()> {
        let dir = tempdir()?;
        let file = dir.path().join("pages.docx");
        let package = Package::new(staged_output(&file)?, "word/document.xml")?;
        let source = pages("A & B\u{c}\u{c}<résumé>\u{c}")?;
        assert_eq!(source.len(), 3);
        write_docx(package, &file, &source)?;
        check_ooxml(&file, "word/document.xml")?;
        let doc = read_part(&file, "word/document.xml")?;
        assert_eq!(doc.matches("pageBreakBefore").count(), 2);
        assert!(doc.contains("A &amp; B"));
        assert!(doc.contains("&lt;résumé&gt;"));
        assert!(staged_output(&file).is_err());
        Ok(())
    }

    #[test]
    fn xlsx_keeps_gaps_numbers_identifiers_and_literal_formulas() -> Result<()> {
        let dir = tempdir()?;
        let file = dir.path().join("table.xlsx");
        let package = Package::new(staged_output(&file)?, "xl/workbook.xml")?;
        write_xlsx(
            package,
            &file,
            &[
                "Name     Units    Total\nCafé     -2       1.50\n=1+1              001",
                "",
            ],
        )?;
        check_ooxml(&file, "xl/workbook.xml")?;
        let sheet = read_part(&file, "xl/worksheets/sheet1.xml")?;
        assert!(sheet.contains(r#"<c r="B2" t="n"><v>-2</v>"#));
        assert!(sheet.contains(r#"<c r="C3" t="inlineStr">"#));
        assert!(sheet.contains(">001</t>"));
        assert!(sheet.contains(">=1+1</t>") && !sheet.contains("<f>"));
        assert!(read_part(&file, "xl/workbook.xml")?.contains("Page 2"));
        assert_eq!(column_name(26), "AA");
        assert_eq!(column_name(16_383), "XFD");
        assert!(!plain_number("1234567890123456"));
        let pdf = dir.path().join("table.pdf");
        office_to_pdf(&file, &pdf)?;
        assert_eq!(lopdf::Document::load(&pdf)?.get_pages().len(), 2);
        Ok(())
    }

    #[test]
    fn pptx_embeds_one_image_per_slide_without_stretching() -> Result<()> {
        let dir = tempdir()?;
        let file = dir.path().join("deck.pptx");
        let image = dir.path().join("page.jpg");
        image::RgbImage::new(10, 20).save(&image)?;
        let package = Package::new(staged_output(&file)?, "ppt/presentation.xml")?;
        write_pptx(package, &file, &[image.clone(), image])?;
        check_ooxml(&file, "ppt/presentation.xml")?;
        assert!(
            read_part(&file, "ppt/slides/_rels/slide2.xml.rels")?.contains("../media/page2.jpg")
        );
        assert_eq!(fit((200, 100), (100, 200))?, (100, 50));
        assert_eq!(fit((100, 200), (200, 100))?, (50, 100));
        Ok(())
    }

    #[test]
    fn invalid_office_input_is_not_published() -> Result<()> {
        let dir = tempdir()?;
        let file = dir.path().join("bad.docx");
        let out = dir.path().join("out.pdf");
        fs::write(&file, b"not an Office archive")?;
        assert!(office_to_pdf(&file, &out).is_err());
        assert!(!out.exists());
        Ok(())
    }
}

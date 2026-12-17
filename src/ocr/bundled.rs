//! Basic no-Python OCR. Preserve page content and add only verified invisible
//! text; do not render the original into a replacement page.

use std::{
    collections::{BTreeSet, HashMap},
    fs::{self, File},
    io::Read,
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use lopdf::{content::Content, dictionary, Dictionary, Document, Object, ObjectId, Stream};
use tempfile::tempdir_in;

use crate::{edit, local_tools};

use super::{has_text, read_pdf_text, run, OcrOptions, MAX_PIXELS};

const MAX_RASTER: u64 = 185 * 1024 * 1024;
const MAX_LAYER: u64 = 8 * 1024 * 1024;
const MAX_OPERATIONS: usize = 131_072;
const MAX_OBJ_ID: u32 = 8_388_607;

pub(super) fn overlay(
    source: &Path,
    output: &Path,
    work: &Path,
    sizes: &[(f64, f64)],
    existing: &[String],
    options: &OcrOptions,
    tessdata: Option<&Path>,
) -> Result<()> {
    let (mut doc, pages) = edit::open(source)?;
    let catalog = doc.catalog()?;
    ensure!(
        !catalog.has(b"AcroForm")
            && !catalog.has(b"OCProperties")
            && !catalog.has(b"StructTreeRoot"),
        "Bundled OCR does not support forms, layers, or tagged PDF structure"
    );
    ensure!(
        pages.len() == sizes.len() && sizes.len() == existing.len(),
        "Cannot verify OCR page order"
    );
    let deadline = Instant::now() + Duration::from_secs((180 + pages.len() as u64 * 120).min(1800));
    let scale = f64::from(options.dpi) / 72.0;

    // Verify every page to be changed before we run any external renderer.
    let mut work_items = Vec::new();
    for (index, id) in pages.iter().copied().enumerate() {
        if !has_text(&existing[index]) {
            let (width, height) = geometry(&doc, id).with_context(|| {
                format!("Unsupported bundled OCR geometry on page {}", index + 1)
            })?;
            let from_poppler = sizes[index];
            ensure!(
                (from_poppler.0 - width).abs() <= 0.1 && (from_poppler.1 - height).abs() <= 0.1,
                "The bundled OCR engines disagree on page {} size",
                index + 1
            );
            let (x, y) = ((width * scale).ceil(), (height * scale).ceil());
            ensure!(
                (1.0..=MAX_PIXELS).contains(&(x * y)) && x <= 20_000.0 && y <= 20_000.0,
                "Page {} is too large for bundled OCR at {} DPI",
                index + 1,
                options.dpi
            );
            work_items.push((index + 1, id, width, height, x as u32, y as u32));
        }
    }

    let mut total_layers = 0_u64;
    for (number, id, width, height, expected_w, expected_h) in work_items {
        let scratch = tempdir_in(work)?;
        let raster = scratch.path().join("scan.png");
        let layer_path = scratch.path().join("layer.pdf");
        let work_page = scratch.path();
        let page_num = number.to_string();
        let dpi = options.dpi.to_string();
        let max_w = (expected_w + 2).to_string();
        let max_h = (expected_h + 2).to_string();
        let mut image = local_tools::command("pdftoppm");
        image
            .args([
                "-f",
                &page_num,
                "-l",
                &page_num,
                "-r",
                &dpi,
                "-cropbox",
                "-singlefile",
                "-png",
                "-W",
                &max_w,
                "-H",
                &max_h,
            ])
            .arg(source);
        run_to(
            &mut image,
            "Poppler (pdftoppm)",
            work_page,
            &raster,
            MAX_RASTER,
            remaining(deadline, 60)?,
        )
        .with_context(|| format!("Could not render OCR page {number}"))?;
        let (w, h) = image::ImageReader::open(&raster)?.into_dimensions()?;
        ensure!(
            w > 0 && h > 0 && w.abs_diff(expected_w) <= 1 && h.abs_diff(expected_h) <= 1,
            "The bundled renderer returned unexpected dimensions on page {number}"
        );

        let mut recognize = local_tools::command("tesseract");
        recognize.arg(&raster).arg("stdout");
        if let Some(tessdata) = tessdata {
            recognize.arg("--tessdata-dir").arg(tessdata);
        }
        recognize
            .args([
                "--dpi",
                &dpi,
                "-l",
                &options.languages,
                "--oem",
                "1",
                "-c",
                "tessedit_create_pdf=1",
                "-c",
                "textonly_pdf=1",
            ])
            .env("OMP_THREAD_LIMIT", "1");
        run_to(
            &mut recognize,
            "Tesseract",
            work_page,
            &layer_path,
            MAX_LAYER,
            remaining(deadline, 180)?,
        )
        .with_context(|| format!("Could not recognize OCR page {number}"))?;
        let searchable = read_pdf_text(&layer_path, work_page, 1)?;
        if !has_text(&searchable[0]) {
            continue;
        }
        total_layers += fs::metadata(&layer_path)?.len();
        ensure!(
            total_layers <= 128 * 1024 * 1024,
            "The OCR text layers exceed their total size limit"
        );
        let layer = Document::load(&layer_path).context("Tesseract did not produce a text PDF")?;
        let layer_pages = layer.get_pages();
        ensure!(
            layer_pages.len() == 1,
            "Tesseract PDF must contain exactly one page"
        );
        let layer_page = layer_pages[&1];
        let (layer_w, layer_h) = geometry(&layer, layer_page)?;
        ensure!(
            (layer_w - f64::from(w) / scale).abs() <= 0.05
                && (layer_h - f64::from(h) / scale).abs() <= 0.05,
            "The OCR text layer does not match the scan size on page {number}"
        );
        let form = invisible_form(&mut doc, &layer, layer_page, layer_w, layer_h)
            .with_context(|| format!("Unsafe or unrecognized OCR layer on page {number}"))?;
        prepend_form(&mut doc, id, form, width / layer_w, height / layer_h)?;
    }

    if doc.version.as_str() < "1.5" {
        doc.version = "1.5".into();
    }
    edit::save(doc, output, pages.len())
}

fn remaining(deadline: Instant, seconds: u64) -> Result<Duration> {
    let left = deadline
        .checked_duration_since(Instant::now())
        .context("Bundled OCR ran out of time")?;
    Ok(left.min(Duration::from_secs(seconds)))
}

fn run_to(
    command: &mut std::process::Command,
    tool: &str,
    work: &Path,
    destination: &Path,
    cap: u64,
    timeout: Duration,
) -> Result<()> {
    let file = File::create(destination)?;
    let status = run(
        command,
        tool,
        work,
        Some((destination.to_owned(), file, cap)),
        timeout,
    )?;
    ensure!(status.success(), "{tool} returned {status}");
    ensure!(
        (1..=cap).contains(&fs::metadata(destination)?.len()),
        "{tool} produced empty or oversized output"
    );
    Ok(())
}

fn number(doc: &Document, object: &Object) -> Result<f64> {
    let value = match doc.dereference(object)?.1 {
        Object::Integer(value) => *value as f64,
        Object::Real(value) => f64::from(*value),
        _ => bail!("Invalid PDF coordinate"),
    };
    ensure!(
        value.is_finite() && value.abs() <= 1.0e7,
        "Invalid PDF coordinate"
    );
    Ok(value)
}

fn rect(doc: &Document, object: &Object) -> Result<[f64; 4]> {
    let [a, b, c, d] = doc.dereference(object)?.1.as_array()?.as_slice() else {
        bail!("Invalid PDF page bounds")
    };
    Ok([
        number(doc, a)?,
        number(doc, b)?,
        number(doc, c)?,
        number(doc, d)?,
    ])
}

fn geometry(doc: &Document, id: ObjectId) -> Result<(f64, f64)> {
    let bounds = rect(
        doc,
        edit::inherited(doc, id, b"MediaBox")?.context("Missing PDF page size")?,
    )?;
    ensure!(
        bounds[0] == 0.0 && bounds[1] == 0.0 && bounds[2] > 0.0 && bounds[3] > 0.0,
        "Bundled OCR requires a standard page origin"
    );
    if let Some(crop) = edit::inherited(doc, id, b"CropBox")? {
        ensure!(
            rect(doc, crop)? == bounds,
            "Bundled OCR cannot align cropped pages"
        );
    }
    if let Some(rotation) = edit::inherited(doc, id, b"Rotate")? {
        ensure!(
            doc.dereference(rotation)?.1.as_i64()?.rem_euclid(360) == 0,
            "Bundled OCR cannot align rotated pages"
        );
    }
    if let Ok(unit) = doc.get_dictionary(id)?.get(b"UserUnit") {
        ensure!(
            number(doc, unit)? == 1.0,
            "Bundled OCR requires standard PDF points"
        );
    }
    Ok((bounds[2], bounds[3]))
}

fn content_refs(doc: &Document, page: ObjectId) -> Result<Vec<Object>> {
    let page = doc.get_dictionary(page)?;
    let Ok(raw) = page.get(b"Contents") else {
        return Ok(Vec::new());
    };
    let (id, object) = doc.dereference(raw)?;
    let refs = match object {
        Object::Null => Vec::new(),
        Object::Stream(_) => vec![Object::Reference(
            id.context("Direct PDF page content stream")?,
        )],
        Object::Array(items) => items.clone(),
        _ => bail!("Unsupported PDF page contents"),
    };
    for r in &refs {
        ensure!(
            r.as_reference().is_ok(),
            "PDF page stream is not an indirect reference"
        );
        doc.dereference(r)?.1.as_stream()?;
    }
    Ok(refs)
}

fn text_content(doc: &Document, id: ObjectId) -> Result<Vec<u8>> {
    let mut content = Vec::new();
    for r in content_refs(doc, id)? {
        let stream = doc.dereference(&r)?.1.as_stream()?;
        ensure!(
            !stream.dict.has(b"F") && !stream.dict.has(b"DecodeParms"),
            "Unsupported OCR stream dictionary"
        );
        let remaining = MAX_LAYER - content.len() as u64;
        if let Ok(filter) = stream.dict.get_deref(b"Filter", doc) {
            ensure!(
                filter.as_name()? == b"FlateDecode",
                "Unsupported OCR stream compression"
            );
            let mut zlib = flate2::read::ZlibDecoder::new(&stream.content[..]);
            (&mut zlib).take(remaining + 1).read_to_end(&mut content)?;
            ensure!(
                zlib.total_in() == stream.content.len() as u64,
                "Invalid compressed OCR stream"
            );
        } else {
            ensure!(
                stream.content.len() as u64 <= remaining,
                "OCR text stream is too large"
            );
            content.extend_from_slice(&stream.content);
        }
        ensure!(
            content.len() as u64 <= MAX_LAYER,
            "OCR text stream is too large"
        );
    }
    Ok(content)
}

fn numeric(o: &Object) -> bool {
    match o {
        Object::Integer(n) => (-10_000_000..=10_000_000).contains(n),
        Object::Real(n) => n.is_finite() && n.abs() <= 1.0e7,
        _ => false,
    }
}

fn check_operands(args: &[Object], count: usize) -> bool {
    args.len() == count && args.iter().all(numeric)
}

fn validate_text(ops: &Content, fonts: &Dictionary) -> Result<BTreeSet<Vec<u8>>> {
    ensure!(
        ops.operations.len() <= MAX_OPERATIONS,
        "OCR returned too many text operations"
    );
    let (mut in_text, mut hidden, mut font_selected, mut depth, mut has_strings) =
        (false, false, false, 0_usize, false);
    let mut names = BTreeSet::new();
    let is_string = |o: &Object| matches!(o, Object::String(bytes, _) if bytes.len() % 2 == 0);
    for step in &ops.operations {
        let args = &step.operands;
        match step.operator.as_str() {
            "q" if !in_text && args.is_empty() && depth < 32 => depth += 1,
            "Q" if !in_text && args.is_empty() && depth > 0 => depth -= 1,
            "cm" if !in_text && check_operands(args, 6) => {}
            "BT" if !in_text && args.is_empty() => {
                in_text = true;
                hidden = false;
                font_selected = false;
            }
            "ET" if in_text && args.is_empty() => in_text = false,
            "Tr" if in_text && matches!(args.as_slice(), [Object::Integer(3)]) => hidden = true,
            "Tf" if in_text && args.len() == 2 && numeric(&args[1]) => {
                let name = args[0].as_name()?;
                ensure!(fonts.has(name), "OCR text refers to an unknown font");
                names.insert(name.to_vec());
                font_selected = true;
            }
            "Tm" if in_text && check_operands(args, 6) => {}
            "Td" | "TD" if in_text && check_operands(args, 2) => {}
            "Tz" | "Tc" | "Tw" | "TL" | "Ts" if in_text && check_operands(args, 1) => {}
            "T*" if in_text && args.is_empty() => {}
            "Tj" if in_text
                && hidden
                && font_selected
                && args.len() == 1
                && is_string(&args[0]) =>
            {
                has_strings = true;
            }
            "TJ" if in_text && hidden && font_selected && args.len() == 1 => {
                ensure!(
                    args[0]
                        .as_array()?
                        .iter()
                        .all(|o| is_string(o) || numeric(o)),
                    "Malformed OCR text array"
                );
                has_strings = true;
            }
            _ => bail!(
                "Unexpected operation in invisible OCR layer: {}",
                step.operator
            ),
        }
    }
    ensure!(
        !in_text && depth == 0 && has_strings,
        "Incomplete invisible OCR text layer"
    );
    Ok(names)
}

fn allowed_font(doc: &Document, value: &Object) -> Result<()> {
    let f = doc.dereference(value)?.1.as_dict()?;
    ensure!(
        f.get_deref(b"Subtype", doc)?.as_name()? == b"Type0"
            && f.get_deref(b"Encoding", doc)?.as_name()? == b"Identity-H",
        "OCR font is not a horizontal composite font"
    );
    let descendants = f.get_deref(b"DescendantFonts", doc)?.as_array()?;
    let [descendant] = descendants.as_slice() else {
        bail!("Unexpected OCR font descendants");
    };
    let cid = doc.dereference(descendant)?.1.as_dict()?;
    ensure!(
        cid.get_deref(b"Subtype", doc)?.as_name()? == b"CIDFontType2",
        "Unexpected OCR glyph font"
    );
    cid.get_deref(b"FontDescriptor", doc)?
        .as_dict()?
        .get_deref(b"FontFile2", doc)?
        .as_stream()?;
    f.get_deref(b"ToUnicode", doc)?.as_stream()?;
    Ok(())
}

fn invisible_form(
    dest: &mut Document,
    layer: &Document,
    page: ObjectId,
    w: f64,
    h: f64,
) -> Result<ObjectId> {
    let page_dict = layer.get_dictionary(page)?;
    ensure!(
        !page_dict.has(b"Annots"),
        "Unexpected annotations in OCR PDF"
    );
    let resources = page_dict.get_deref(b"Resources", layer)?.as_dict()?;
    let fonts = resources.get_deref(b"Font", layer)?.as_dict()?;
    let ops =
        Content::decode(&text_content(layer, page)?).context("Cannot read OCR text operators")?;
    let used = validate_text(&ops, fonts)?;
    let mut mapped = Dictionary::new();
    let mut importer = FontImporter {
        from: layer,
        into: dest,
        ids: HashMap::new(),
    };
    for name in used {
        let font = fonts.get(&name)?;
        allowed_font(layer, font)?;
        mapped.set(name, importer.copy(font, 0)?);
    }
    let data = ops.encode()?;
    // Re-encode only the recognized and validated operators. No bytes from an
    // unexplained tail of a generated content stream are copied into the form.
    ensure!(
        data.len() as u64 <= MAX_LAYER,
        "OCR text operators exceed the size limit"
    );
    let mut form = Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "FormType" => 1,
            "BBox" => vec![0.into(),0.into(),w.into(),h.into()],
            "Resources" => dictionary! {"Font" => mapped},
        },
        data,
    );
    form.compress()?;
    add(dest, form.into())
}

struct FontImporter<'a> {
    from: &'a Document,
    into: &'a mut Document,
    ids: HashMap<ObjectId, ObjectId>,
}

impl FontImporter<'_> {
    fn copy(&mut self, value: &Object, depth: usize) -> Result<Object> {
        ensure!(depth < 64, "OCR font data is too deeply nested");
        Ok(match value {
            Object::Reference(id) => {
                if let Some(mapped) = self.ids.get(id) {
                    return Ok(Object::Reference(*mapped));
                }
                ensure!(self.ids.len() < 128, "OCR font has too many resources");
                let value = self
                    .from
                    .objects
                    .get(id)
                    .context("Missing OCR font resource")?;
                let mapped = add(self.into, Object::Null)?;
                self.ids.insert(*id, mapped);
                let copied = self.copy(value, depth + 1)?;
                self.into.set_object(mapped, copied);
                Object::Reference(mapped)
            }
            Object::Dictionary(dict) => Object::Dictionary(self.copy_dict(dict, depth)?),
            Object::Stream(stream) => {
                ensure!(
                    !stream.dict.has(b"F") && stream.content.len() as u64 <= MAX_LAYER,
                    "Unsupported OCR font stream"
                );
                Object::Stream(Stream::new(
                    self.copy_dict(&stream.dict, depth)?,
                    stream.content.clone(),
                ))
            }
            Object::Array(items) => Object::Array(
                items
                    .iter()
                    .map(|item| self.copy(item, depth + 1))
                    .collect::<Result<_>>()?,
            ),
            value => value.clone(),
        })
    }

    fn copy_dict(&mut self, dict: &Dictionary, depth: usize) -> Result<Dictionary> {
        ensure!(
            !matches!(
                dict.get_type(),
                Ok(b"Page" | b"Pages" | b"Catalog" | b"Action" | b"XObject")
            ) && ![b"A".as_slice(), b"AA", b"JS", b"OpenAction"]
                .iter()
                .any(|key| dict.has(key)),
            "Unexpected active object in OCR font"
        );
        let mut copied = Dictionary::new();
        for (k, v) in dict.iter() {
            copied.set(k.clone(), self.copy(v, depth + 1)?);
        }
        Ok(copied)
    }
}

fn add(doc: &mut Document, object: Object) -> Result<ObjectId> {
    ensure!(
        doc.max_id < MAX_OBJ_ID,
        "PDF object number exceeds the supported range"
    );
    Ok(doc.add_object(object))
}

fn prepend_form(
    doc: &mut Document,
    page: ObjectId,
    form: ObjectId,
    sx: f64,
    sy: f64,
) -> Result<()> {
    ensure!(
        (0.95..=1.05).contains(&sx) && (0.95..=1.05).contains(&sy),
        "OCR alignment scale exceeds the supported range"
    );
    let mut content = content_refs(doc, page)?;
    let mut resources = match edit::inherited(doc, page, b"Resources")? {
        Some(value) => doc.dereference(value)?.1.as_dict()?.clone(),
        None => Dictionary::new(),
    };
    let mut xobjects = match resources.get_deref(b"XObject", doc) {
        Ok(object) => object.as_dict()?.clone(),
        Err(_) => Dictionary::new(),
    };
    let name = (0..4096)
        .map(|i| format!("ClerkOCR{i}"))
        .find(|name| !xobjects.has(name.as_bytes()))
        .context("Too many page image resources for OCR")?;
    xobjects.set(name.as_bytes(), form);
    resources.set("XObject", xobjects);
    // It is safe to run the self-contained invisible form before the existing
    // page instructions. The source's graphics and text state start unchanged.
    let commands = format!("q {sx:.9} 0 0 {sy:.9} 0 0 cm /{name} Do Q\n");
    let overlay = add(
        doc,
        Stream::new(Dictionary::new(), commands.into_bytes()).into(),
    )?;
    content.insert(0, Object::Reference(overlay));
    let page = doc.get_dictionary_mut(page)?;
    page.set("Resources", resources);
    page.set("Contents", content);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ocr::{compare_text, installed_languages, page_sizes};

    #[test]
    fn flags_visible_or_unsupported_ocr_operations() -> Result<()> {
        let fonts = dictionary! { "F" => Object::Null };
        for (raw, expected) in [
            (
                b"q 120 0 0 180 0 0 cm Q BT 3 Tr /F 12 Tf [<0041>] TJ ET".as_slice(),
                true,
            ),
            (b"BT /F 12 Tf [<0041>] TJ ET".as_slice(), false),
            (b"BT 0 Tr /F 12 Tf (Hi) Tj ET".as_slice(), false),
            (
                b"q /Image Do Q BT 3 Tr /F 12 Tf [<0041>] TJ ET".as_slice(),
                false,
            ),
            (b"BT 3 Tr /F 12 Tf [(A)] TJ ET".as_slice(), false),
        ] {
            let ops = Content::decode(raw)?;
            assert_eq!(validate_text(&ops, &fonts).is_ok(), expected);
        }
        Ok(())
    }

    #[test]
    fn bundled_tesseract_overlay_leaves_rendered_pages_identical() -> Result<()> {
        for (tool, version) in [
            ("tesseract", "--version"),
            ("pdftoppm", "-v"),
            ("pdftotext", "-v"),
            ("pdfinfo", "-v"),
        ] {
            if !local_tools::command(tool)
                .arg(version)
                .output()
                .is_ok_and(|o| o.status.success())
            {
                return Ok(());
            }
        }
        let dir = tempfile::tempdir()?;
        let work = dir.path();
        if !installed_languages(work)?.contains("eng") {
            return Ok(());
        }
        let digital = work.join("original digital.pdf");
        crate::ocr::tests::demo_pdf().save(&digital)?;
        let frames = crate::images::pdf_to_jpg(&digital, &work.join("frames"), 300)?;
        let scanned = work.join("original scan.pdf");
        crate::images::jpg_to_pdf(&frames, &scanned)?;
        let input = work.join("mixed.pdf");
        edit::merge(&[digital, scanned], &input)?;
        let original = fs::read(&input)?;
        let sizes = page_sizes(&input, work)?;
        let original_text = read_pdf_text(&input, work, 2)?;
        assert!(has_text(&original_text[0]));
        assert!(!has_text(&original_text[1]));

        let output = work.join("searchable.pdf");
        overlay(
            &input,
            &output,
            work,
            &sizes,
            &original_text,
            &OcrOptions::default(),
            None,
        )?;
        let recognized = read_pdf_text(&output, work, 2)?;
        assert!(recognized[1].contains("The Clerk reads local scanned documents reliably."));
        let result = compare_text(&original_text, &recognized)?;
        assert_eq!(result.recognized_pages, 1);
        assert_eq!(result.skipped_text_pages, 1);
        assert_eq!(fs::read(&input)?, original);
        assert_eq!(page_sizes(&output, work)?, sizes);
        for n in ["1", "2"] {
            let render = |pdf: &Path, file: &Path| {
                let mut command = local_tools::command("pdftoppm");
                command
                    .args(["-f", n, "-l", n, "-singlefile", "-r", "120"])
                    .arg(pdf);
                run_to(
                    &mut command,
                    "Poppler test render",
                    work,
                    file,
                    16 * 1024 * 1024,
                    Duration::from_secs(30),
                )
            };
            let a = work.join("original.ppm");
            let b = work.join("with-ocr.ppm");
            render(&input, &a)?;
            render(&output, &b)?;
            assert_eq!(
                fs::read(a)?,
                fs::read(b)?,
                "OCR changed visible pixels on page {n}"
            );
        }
        Ok(())
    }
}

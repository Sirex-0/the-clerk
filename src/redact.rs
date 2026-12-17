//! Destructive, image-only redaction. No original PDF objects reach the result.
use std::{
    collections::HashSet,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{absolute, Path},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use lopdf::{dictionary, Document, Object, ObjectId, Stream};
use tempfile::NamedTempFile;

const MAX_INPUT_BYTES: u64 = 128 * 1024 * 1024;
const MAX_PAGES: usize = 250;
const MAX_PAGE_PIXELS: u64 = 24_000_000;
const MAX_TOTAL_PIXELS: u64 = 100_000_000;

#[derive(Clone, Copy, Debug)]
struct Page {
    width: f64,
    height: f64,
    rotation: i64,
}

impl Page {
    fn visible_size(self) -> (f64, f64) {
        if matches!(self.rotation, 90 | 270) {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        }
    }

    fn raster_size(self, dpi: u32) -> Result<(u32, u32)> {
        let (w, h) = self.visible_size();
        let w = (w * f64::from(dpi) / 72.0).ceil() as u32;
        let h = (h * f64::from(dpi) / 72.0).ceil() as u32;
        // Allow one pixel for rounding differences between the two PDF parsers.
        ensure!(
            (1..=12_000).contains(&w)
                && (1..=12_000).contains(&h)
                && u64::from(w + 1) * u64::from(h + 1) <= MAX_PAGE_PIXELS,
            "A page is too large to rasterize. Try a lower DPI"
        );
        Ok((w, h))
    }
}

fn geometry(doc: &Document, id: ObjectId) -> Result<Page> {
    let attribute = |key: &[u8]| -> Result<Option<&Object>> {
        crate::edit::inherited(doc, id, key)?
            .map(|value| Ok(doc.dereference(value)?.1))
            .transpose()
    };
    let number = |value: &Object| -> Result<f64> {
        match doc.dereference(value)?.1 {
            Object::Integer(v) => Ok(*v as f64),
            Object::Real(v) if v.is_finite() => Ok(f64::from(*v)),
            _ => bail!("Invalid PDF page box"),
        }
    };
    let page_box = |value: &Object| -> Result<[f64; 4]> {
        let [l, b, r, t] = value.as_array()?.as_slice() else {
            bail!("Invalid PDF page box");
        };
        Ok([number(l)?, number(b)?, number(r)?, number(t)?])
    };
    let [x, y, width, height] = page_box(attribute(b"MediaBox")?.context("No MediaBox")?)?;
    ensure!(
        x == 0.0
            && y == 0.0
            && (1.0..=14_400.0).contains(&width)
            && (1.0..=14_400.0).contains(&height),
        "Redaction requires a standard, zero-origin MediaBox"
    );
    if let Some(crop) = attribute(b"CropBox")? {
        ensure!(
            page_box(crop)? == [x, y, width, height],
            "Redaction does not yet support a CropBox different from the MediaBox"
        );
    }
    if let Some(unit) = attribute(b"UserUnit")? {
        ensure!(
            number(unit)? == 1.0,
            "Redaction requires a standard PDF UserUnit of 1"
        );
    }
    let rotate = attribute(b"Rotate")?
        .map(Object::as_i64)
        .transpose()?
        .unwrap_or(0);
    ensure!(
        rotate % 90 == 0 && i32::try_from(rotate).is_ok(),
        "Redaction requires page rotation in 90° steps"
    );
    Ok(Page {
        width,
        height,
        rotation: rotate.rem_euclid(360),
    })
}

// Keep converter subprocesses noninteractive, bounded, and local. Never echo
// their diagnostics into the UI; they can contain snippets of a private input.
fn poppler(
    cmd: &mut Command,
    dir: &Path,
    max_output: u64,
    until: Instant,
) -> Result<NamedTempFile> {
    let tool = cmd.get_program().to_string_lossy().into_owned();
    let output = NamedTempFile::new_in(dir)?;
    let mut diagnostics = NamedTempFile::new_in(dir)?;
    let mut child = cmd
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(output.reopen()?)
        .stderr(diagnostics.reopen()?)
        .spawn()
        .with_context(|| format!("Could not run {tool}. Install Poppler and add it to PATH"))?;
    let until = until.min(Instant::now() + Duration::from_secs(45));
    let result = (|| -> Result<()> {
        loop {
            ensure!(
                output.as_file().metadata()?.len() <= max_output,
                "{tool} output limit exceeded"
            );
            ensure!(
                diagnostics.as_file().metadata()?.len() <= 256 * 1024,
                "{tool} diagnostic limit exceeded"
            );
            if let Some(status) = child.try_wait()? {
                ensure!(status.success(), "{tool} could not read or render this PDF");
                break;
            }
            ensure!(Instant::now() < until, "{tool} timed out");
            thread::sleep(Duration::from_millis(30));
        }
        Ok(())
    })();
    if let Err(err) = result {
        let _ = child.kill();
        let _ = child.wait();
        return Err(err);
    }
    // One more check after exit in case the subprocess wrote between polls.
    ensure!(
        output.as_file().metadata()?.len() <= max_output,
        "{tool} output limit exceeded"
    );
    ensure!(
        diagnostics.as_file().metadata()?.len() <= 256 * 1024,
        "{tool} diagnostic limit exceeded"
    );
    let mut log = Vec::new();
    diagnostics.as_file_mut().read_to_end(&mut log)?;
    ensure!(
        !String::from_utf8_lossy(&log).lines().any(|line| {
            line.starts_with("Syntax Error") || line.starts_with("Command Line Error")
        }),
        "{tool} reported unrecoverable PDF syntax; no redaction was saved"
    );
    Ok(output)
}

fn confirm_geometry(snapshot: &Path, pages: &[Page], until: Instant) -> Result<()> {
    let dir = snapshot.parent().context("Missing temporary directory")?;
    let mut info = poppler(
        crate::local_tools::command("pdfinfo")
            .args(["-box", "-enc", "UTF-8", "-f", "1", "-l"])
            .arg(MAX_PAGES.to_string())
            .arg(snapshot),
        dir,
        2 * 1024 * 1024,
        until,
    )?;
    let mut bytes = Vec::new();
    info.as_file_mut().read_to_end(&mut bytes)?;
    let info = String::from_utf8_lossy(&bytes);
    let (_, details) = info
        .rsplit_once("\nPages:")
        .context("Could not verify PDF page count")?;
    let mut lines = details.lines();
    let count: usize = lines.next().context("No page count")?.trim().parse()?;
    ensure!(count == pages.len(), "PDF readers disagree on page count");
    let mut checked = vec![[false; 4]; count];
    for line in lines.filter(|line| line.starts_with("Page ")) {
        let fields: Vec<_> = line.split_whitespace().collect();
        let ["Page", n, kind, tail @ ..] = fields.as_slice() else {
            continue;
        };
        let n: usize = n.parse()?;
        let i = n
            .checked_sub(1)
            .filter(|&i| i < pages.len())
            .context("Unexpected page number")?;
        let p = pages[i];
        let matches = |s: &str, expected: f64| -> bool {
            s.parse::<f64>().is_ok_and(|v| (v - expected).abs() <= 0.01)
        };
        let (field, valid) = match (*kind, tail) {
            ("size:", [w, "x", h, "pts", ..]) => (0, matches(w, p.width) && matches(h, p.height)),
            ("rot:", [a]) => (1, a.parse::<i64>()?.rem_euclid(360) == p.rotation),
            ("MediaBox:", [l, b, r, t]) => (
                2,
                matches(l, 0.) && matches(b, 0.) && matches(r, p.width) && matches(t, p.height),
            ),
            ("CropBox:", [l, b, r, t]) => (
                3,
                matches(l, 0.) && matches(b, 0.) && matches(r, p.width) && matches(t, p.height),
            ),
            _ => continue,
        };
        ensure!(
            valid && !checked[i][field],
            "PDF readers disagree on page {n} geometry; no redaction was saved"
        );
        checked[i][field] = true;
    }
    ensure!(
        checked.iter().all(|page| page.iter().all(|ok| *ok)),
        "Could not verify every PDF page box and rotation"
    );
    Ok(())
}

struct Raster {
    width: u32,
    height: u32,
    rgb: Vec<u8>,
}

fn rasterize(
    snapshot: &Path,
    page: u32,
    dpi: u32,
    size: (u32, u32),
    until: Instant,
) -> Result<Raster> {
    let (w, h) = size;
    // Poppler clips in render pixels. One extra pixel leaves room to detect
    // a dimension disagreement without allowing an unexpectedly large image.
    let mut file = poppler(
        crate::local_tools::command("pdftoppm")
            .args(["-singlefile", "-cropbox", "-f"])
            .arg(page.to_string())
            .arg("-l")
            .arg(page.to_string())
            .arg("-r")
            .arg(dpi.to_string())
            .arg("-W")
            .arg((w + 2).to_string())
            .arg("-H")
            .arg((h + 2).to_string())
            .arg(snapshot),
        snapshot.parent().context("Missing temporary directory")?,
        u64::from(w + 2) * u64::from(h + 2) * 3 + 128,
        until,
    )?;
    read_ppm(file.as_file_mut(), size).with_context(|| format!("Invalid raster on page {page}"))
}

// Accept only the raw, tightly packed P6 format emitted by pdftoppm. Keep
// its header and any trailing data out of the output PDF.
fn read_ppm(input: &mut File, (expect_w, expect_h): (u32, u32)) -> Result<Raster> {
    let mut prefix = [0; 64];
    let got = input.read(&mut prefix)?;
    let mut lines = prefix[..got].splitn(4, |&b| b == b'\n');
    ensure!(lines.next() == Some(b"P6"), "Missing raw RGB raster header");
    let dimensions = std::str::from_utf8(lines.next().context("Missing raster size")?)?;
    let (w, h) = dimensions.split_once(' ').context("Invalid raster size")?;
    let (width, height): (u32, u32) = (w.parse()?, h.parse()?);
    ensure!(
        lines.next() == Some(b"255"),
        "Unexpected raster color range"
    );
    let offset = lines
        .next()
        .map(|tail| got - tail.len())
        .context("Incomplete raster header")?;
    ensure!(
        width > 0 && height > 0 && width.abs_diff(expect_w) <= 1 && height.abs_diff(expect_h) <= 1,
        "Rendered dimensions do not match verified page geometry"
    );
    let len = width as usize * height as usize * 3;
    ensure!(
        input.metadata()?.len() == (offset + len) as u64,
        "Unexpected RGB raster length"
    );
    input.seek(SeekFrom::Start(offset as u64))?;
    let mut rgb = vec![0; len];
    input.read_exact(&mut rgb)?;
    Ok(Raster { width, height, rgb })
}

fn mask(raster: &mut Raster, rect: [f64; 4], dpi: u32) -> Result<()> {
    let [x, y, width, height] = rect;
    let s = f64::from(dpi) / 72.0;
    // Round outwards and include an extra pixel on all sides for renderer
    // edge rounding / antialiasing. Do not blend any removed pixels back.
    let left = ((x * s).floor() as u32).saturating_sub(1).min(raster.width);
    let top = ((y * s).floor() as u32)
        .saturating_sub(1)
        .min(raster.height);
    let right = (((x + width) * s).ceil() as u32 + 1).min(raster.width);
    let bottom = (((y + height) * s).ceil() as u32 + 1).min(raster.height);
    ensure!(
        left < right && top < bottom,
        "Redaction does not cover any rendered pixels"
    );
    let stride = raster.width as usize * 3;
    for y in top as usize..bottom as usize {
        raster.rgb[y * stride + left as usize * 3..y * stride + right as usize * 3].fill(0);
    }
    Ok(())
}

fn add_page(dest: &mut Document, parent: ObjectId, page: Page, raster: Raster) -> Result<Object> {
    let mut rgb = Stream::new(
        dictionary! {
            "Type" => "XObject", "Subtype" => "Image", "Width" => raster.width,
            "Height" => raster.height, "BitsPerComponent" => 8, "ColorSpace" => "DeviceRGB",
        },
        raster.rgb,
    );
    rgb.compress()?;
    let image = dest.add_object(rgb);
    let (w, h) = page.visible_size();
    let draw = format!("q\n{w} 0 0 {h} 0 0 cm\n/Raster Do\nQ\n");
    let commands = dest.add_object(Stream::new(dictionary! {}, draw.into_bytes()));
    Ok(dest
        .add_object(dictionary! {
            "Type" => "Page", "Parent" => parent, "Contents" => commands,
            "Resources" => dictionary! { "XObject" => dictionary! { "Raster" => image } },
            "MediaBox" => vec![0.into(), 0.into(), w.into(), h.into()],
        })
        .into())
}

/// Permanently remove a rectangle on the selected one-based pages. The
/// rectangle is [x, y, width, height] in visible PDF points from top-left;
/// an empty page list selects all pages. The output flattens **every** page.
/// Only standard zero-origin page boxes, UserUnit 1, and quarter turns work.
pub fn redact(input: &Path, output: &Path, pages: &[u32], rect: [f64; 4], dpi: u32) -> Result<()> {
    ensure!(
        (72..=300).contains(&dpi),
        "Choose redaction DPI from 72 to 300"
    );
    ensure!(
        !output.try_exists()?,
        "Output already exists: {}",
        output.display()
    );
    ensure!(input.is_file(), "Choose a local PDF file");
    let [x, y, width, height] = rect;
    ensure!(
        rect.iter().all(|v| v.is_finite())
            && x >= 0.0
            && y >= 0.0
            && width > 0.0
            && height > 0.0
            && x + width > x
            && y + height > y,
        "Choose a finite, positive redaction rectangle inside the page"
    );
    let work = tempfile::tempdir()?;
    // Inspect and render the same private snapshot, even if the source changes.
    let snapshot = absolute(work.path())?.join("input.pdf");
    {
        let mut source = File::open(input)?.take(MAX_INPUT_BYTES + 1);
        let mut copy = File::create(&snapshot)?;
        ensure!(
            io::copy(&mut source, &mut copy)? <= MAX_INPUT_BYTES,
            "Redaction supports PDFs up to 128 MiB"
        );
        copy.flush()?;
    }
    let (input, ids) =
        crate::edit::open(&snapshot).context("Could not validate the PDF for redaction")?;
    ensure!(
        ids.len() <= MAX_PAGES,
        "Redaction supports PDFs up to {MAX_PAGES} pages"
    );
    let targets: HashSet<_> = crate::edit::selection(&ids, pages)?.into_iter().collect();
    let mut verified = Vec::with_capacity(ids.len());
    let mut sizes = Vec::with_capacity(ids.len());
    let mut pixels = 0;
    for (i, id) in ids.iter().enumerate() {
        let n = i + 1;
        let p =
            geometry(&input, *id).with_context(|| format!("Cannot verify geometry of page {n}"))?;
        if targets.contains(id) {
            let (w, h) = p.visible_size();
            ensure!(
                x + width <= w && y + height <= h,
                "Rectangle extends outside page {n} ({w:.2} × {h:.2} points)"
            );
        }
        let (w, h) = p.raster_size(dpi)?;
        pixels += u64::from(w + 1) * u64::from(h + 1);
        ensure!(
            pixels <= MAX_TOTAL_PIXELS,
            "PDF too large to flatten at this DPI; lower DPI or split it first"
        );
        verified.push(p);
        sizes.push((w, h));
    }
    // From this point forward no output operation can access the parsed input.
    drop(input);
    let until = Instant::now() + Duration::from_secs(180);
    confirm_geometry(&snapshot, &verified, until)?;
    let mut dest = Document::with_version("1.5");
    let parent = dest.new_object_id();
    let mut kids = Vec::with_capacity(ids.len());
    for (i, ((&id, page), size)) in ids.iter().zip(verified).zip(sizes).enumerate() {
        let mut raster = rasterize(&snapshot, i as u32 + 1, dpi, size, until)?;
        if targets.contains(&id) {
            mask(&mut raster, rect, dpi)?;
        }
        kids.push(add_page(&mut dest, parent, page, raster)?);
    }
    let count = kids.len();
    dest.set_object(
        parent,
        dictionary! { "Type" => "Pages", "Count" => count as u32, "Kids" => kids },
    );
    let root = dest.add_object(dictionary! { "Type" => "Catalog", "Pages" => parent });
    dest.trailer.set("Root", root);
    crate::edit::save(dest, output, count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture(path: &Path, cropped: bool) -> Result<()> {
        let mut doc = Document::with_version("1.5");
        let parent = doc.new_object_id();
        let font = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica",
        });
        let note = doc.add_object(dictionary! {
            "Type" => "Annot", "Subtype" => "Text",
            "Rect" => vec![90.into(), 4.into(), 104.into(), 18.into()],
            "Contents" => Object::string_literal("PRIVATE_ANNOTATION"),
        });
        let attachment = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "EmbeddedFile",
            },
            b"PRIVATE_ATTACHMENT".to_vec(),
        ));
        let file = doc.add_object(dictionary! {
            "Type" => "Filespec", "F" => Object::string_literal("private.txt"),
            "EF" => dictionary! { "F" => attachment },
        });
        let mut kids = Vec::new();
        for (i, rotation) in [0, 90, 0].into_iter().enumerate() {
            let text = ["PRIVATE_TEXT", "PRIVATE_ROTATED", "PRESERVE_VISIBLE"][i];
            let paint = format!(
                "0.85 0.8 0.3 rg 0 0 120 80 re f\n0.15 0.8 0.2 rg 70 0 50 80 re f\n\
                0 0 0 rg BT /F1 8 Tf 12 57 Td ({text}) Tj 3 Tr (PRIVATE_INVISIBLE_TEXT) Tj ET\n"
            );
            let stream = doc.add_object(Stream::new(dictionary! {}, paint.into_bytes()));
            let mut page = dictionary! {
                "Type" => "Page", "Parent" => parent, "Contents" => stream, "Rotate" => rotation,
                "Resources" => dictionary! { "Font" => dictionary! { "F1" => font } },
                "Annots" => vec![Object::Reference(note)],
            };
            if i == 0 && cropped {
                page.set("CropBox", vec![1.into(), 2.into(), 90.into(), 70.into()]);
            }
            kids.push(Object::Reference(doc.add_object(page)));
        }
        doc.set_object(
            parent,
            dictionary! {
                "Type" => "Pages", "Kids" => kids, "Count" => 3,
                "MediaBox" => vec![0.into(), 0.into(), 120.into(), 80.into()],
            },
        );
        let root = doc.add_object(dictionary! {
            "Type" => "Catalog", "Pages" => parent,
            "Names" => dictionary! { "EmbeddedFiles" => dictionary! {
                "Names" => vec![Object::string_literal("private.txt"), file.into()]
            }},
        });
        let info =
            doc.add_object(dictionary! { "Title" => Object::string_literal("PRIVATE_TITLE") });
        doc.trailer.set("Root", root);
        doc.trailer.set("Info", info);
        doc.save(path)?;
        Ok(())
    }

    #[test]
    fn rejects_bad_geometry_and_preserves_existing_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("input.pdf");
        let crop = dir.path().join("cropped.pdf");
        let out = dir.path().join("output.pdf");
        fixture(&input, false)?;
        fixture(&crop, true)?;
        for (pdf, selection, rect) in [
            (&input, &[1_u32][..], [-1., 12., 20., 20.]),
            (&input, &[1][..], [1., 12., 20., f64::INFINITY]),
            (&input, &[1][..], [1., 12., 0., 20.]),
            (&input, &[2][..], [70., 2., 20., 20.]),
            (&input, &[4][..], [12., 5., 20., 20.]),
            (&input, &[1, 1][..], [12., 5., 20., 20.]),
            (&crop, &[1][..], [12., 5., 20., 20.]),
        ] {
            assert!(redact(pdf, &out, selection, rect, 144).is_err());
            assert!(!out.exists());
        }
        let before = fs::read(&input)?;
        assert!(redact(&input, &input, &[1], [1., 12., 9., 20.], 144).is_err());
        assert_eq!(fs::read(&input)?, before);
        fs::write(&out, b"existing data")?;
        assert!(redact(&input, &out, &[], [1., 12., 9., 20.], 144).is_err());
        assert_eq!(fs::read(&out)?, b"existing data");
        Ok(())
    }

    #[test]
    fn mask_erases_all_color_channels_with_outward_rounding() -> Result<()> {
        let mut raster = Raster {
            width: 10,
            height: 10,
            rgb: vec![213; 300],
        };
        mask(&mut raster, [2.05, 3.25, 3.1, 0.6], 72)?;
        for y in 0..10 {
            for x in 0..10 {
                let i = y * 30 + x * 3;
                let erased = (1..7).contains(&x) && (2..5).contains(&y);
                assert_eq!(raster.rgb[i..i + 3], [if erased { 0 } else { 213 }; 3]);
            }
        }
        Ok(())
    }

    #[test]
    fn poppler_erases_pixels_and_copies_no_pdf_objects() -> Result<()> {
        if ["pdfinfo", "pdftoppm"]
            .iter()
            .any(|tool| Command::new(tool).arg("-v").output().is_err())
        {
            eprintln!("skipping redaction render test; Poppler is not available");
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("-original proof.pdf");
        let output = dir.path().join("redacted.pdf");
        fixture(&input, false)?;
        let original = fs::read(&input)?;
        assert!(Document::load(&input)?
            .extract_text(&[1])?
            .contains("PRIVATE_TEXT"));
        let rect = [8., 8., 68., 28.];
        redact(&input, &output, &[1, 2], rect, 144)?;
        assert_eq!(fs::read(&input)?, original);
        let result = Document::load(&output)?;
        assert_eq!(result.page_iter().count(), 3);
        assert!(!result.trailer.has(b"Info"));
        assert!(!result.catalog()?.has(b"Names"));
        assert!(!result.catalog()?.has(b"AcroForm"));
        assert!(!fs::read(&output)?
            .windows(b"PRIVATE_".len())
            .any(|word| word == b"PRIVATE_"));

        let deadline = Instant::now() + Duration::from_secs(45);
        for (i, id) in result.page_iter().enumerate() {
            let page = result.get_dictionary(id)?;
            assert!(!page.has(b"Rotate"));
            assert!(!page.has(b"Annots"));
            let fonts = result.get_page_fonts(id)?;
            assert!(fonts.is_empty());
            let images = result.get_page_images(id)?;
            assert_eq!(images.len(), 1);
            let image = result.get_object(images[0].id)?.as_stream()?;
            let rgb = image.decompressed_content()?;
            let size = if i == 1 { (160, 240) } else { (240, 160) };
            assert_eq!((images[0].width as u32, images[0].height as u32), size);
            // Compare against actual rendered input, not just the mask color.
            // A no-op replacement or copied invisible layer would fail.
            let original = rasterize(&input, i as u32 + 1, 144, size, deadline)?;
            let mut expected = Raster {
                width: original.width,
                height: original.height,
                rgb: original.rgb.clone(),
            };
            if i < 2 {
                mask(&mut expected, rect, 144)?;
                assert_ne!(expected.rgb, original.rgb);
                let inside = (20 * size.0 as usize + 20) * 3;
                assert_eq!(rgb[inside..inside + 3], [0, 0, 0]);
            }
            assert_eq!(rgb, expected.rgb);
            let output = rasterize(&output, i as u32 + 1, 144, size, deadline)?;
            if i < 2 {
                let inside = (20 * size.0 as usize + 20) * 3;
                assert_eq!(output.rgb[inside..inside + 3], [0, 0, 0]);
            }
        }
        Ok(())
    }
}

//! Local JPEG conversion. The original JPEG streams, including EXIF metadata,
//! are embedded verbatim; page transforms handle rotation without recompression.
use std::{
    fs,
    io::{Cursor, Read, Seek, SeekFrom},
    path::{absolute, Path, PathBuf},
    process::Command,
};

use anyhow::{bail, ensure, Context, Result};
use image::{codecs::jpeg::JpegDecoder, metadata::Orientation, ImageDecoder};
use lopdf::{dictionary, Document, Object, Stream};
use tempfile::{NamedTempFile, TempPath};

const MAX_PAGES: usize = 1_000;
const MAX_PIXELS: u64 = 64_000_000;

fn poppler(cmd: &mut Command) -> Result<Vec<u8>> {
    let tool = cmd.get_program().to_string_lossy().into_owned();
    let result = cmd.env("LC_ALL", "C").output().with_context(|| {
        format!("Could not run {tool}. Install Poppler and add its bin folder to PATH")
    })?;
    if !result.status.success() {
        let error = String::from_utf8_lossy(&result.stderr);
        bail!(
            "{tool} failed: {}",
            error.trim().chars().take(512).collect::<String>()
        );
    }
    Ok(result.stdout)
}

// Ask the same rendering engine for each visible page size before rasterizing.
// Checking only the first page misses mixed-size documents and oversized plans.
fn check_render_size(pdf: &Path, dpi: u32) -> Result<usize> {
    let info = poppler(
        crate::local_tools::command("pdfinfo")
            .args(["-f", "1", "-l"])
            .arg(MAX_PAGES.to_string())
            .arg(pdf),
    )?;
    let info = String::from_utf8_lossy(&info);
    let (_, details) = info
        .rsplit_once("\nPages:")
        .context("No PDF page count found")?;
    let mut lines = details.lines();
    let pages: usize = lines.next().unwrap_or_default().trim().parse()?;
    ensure!(
        (1..=MAX_PAGES).contains(&pages),
        "Select a PDF with 1 to {MAX_PAGES} pages"
    );
    let mut seen = 0;
    let mut total = 0.0;
    for line in lines.filter(|s| s.starts_with("Page ")) {
        let fields: Vec<_> = line.split_whitespace().collect();
        let ["Page", n, "size:", w, "x", h, "pts", ..] = fields.as_slice() else {
            continue;
        };
        let pixels =
            |s: &str| -> Result<f64> { Ok((s.parse::<f64>()? * dpi as f64 / 72.0).ceil()) };
        let (w, h) = (pixels(w)?, pixels(h)?);
        seen += 1;
        ensure!(n.parse::<usize>()? == seen, "Unexpected PDF page order");
        ensure!(
            (1.0..=65_500.0).contains(&w)
                && (1.0..=65_500.0).contains(&h)
                && w * h <= MAX_PIXELS as f64,
            "Page {n} is too large for JPEG at {dpi} DPI. Choose a lower DPI"
        );
        total += w * h;
    }
    ensure!(seen == pages, "Could not verify all {pages} page sizes");
    ensure!(
        total <= 2_000_000_000.0,
        "Export fewer pages or choose a lower DPI"
    );
    Ok(pages)
}

/// Render the visible area of each page, in page order, to page-0001.jpg etc.
/// Existing files are never overwritten, including when a name becomes occupied
/// while Poppler is running.
pub fn pdf_to_jpg(input: &Path, output_dir: &Path, dpi: u32) -> Result<Vec<PathBuf>> {
    ensure!((36..=600).contains(&dpi), "Choose a DPI from 36 to 600");
    ensure!(input.is_file(), "Not a PDF file: {}", input.display());
    let pdf = absolute(input)?; // Poppler must not parse a leading '-' as an option.
    let count = check_render_size(&pdf, dpi)?;
    let outputs: Vec<_> = (1..=count)
        .map(|n| output_dir.join(format!("page-{n:04}.jpg")))
        .collect();
    for path in &outputs {
        ensure!(
            !path.try_exists()?,
            "File already exists: {}",
            path.display()
        );
    }
    fs::create_dir_all(output_dir)
        .with_context(|| format!("Cannot create {}", output_dir.display()))?;
    let staging = tempfile::tempdir_in(absolute(output_dir)?)?;
    poppler(
        crate::local_tools::command("pdftoppm")
            .args(["-cropbox", "-jpeg", "-jpegopt", "quality=90", "-r"])
            .arg(dpi.to_string())
            .arg("-l")
            .arg(count.to_string())
            .arg(pdf)
            .arg(staging.path().join("page")),
    )?;

    // Poppler pads with as many digits as there are in the PDF's page count.
    let digits = count.to_string().len();
    let mut rendered = Vec::with_capacity(count);
    for n in 1..=count {
        let file = staging.path().join(format!("page-{n:0digits$}.jpg"));
        let mut jpg =
            fs::File::open(&file).with_context(|| format!("Missing rendered page {n}"))?;
        let mut tail = [0; 2];
        jpg.seek(SeekFrom::End(-2))?;
        jpg.read_exact(&mut tail)?;
        ensure!(
            tail == [0xff, 0xd9],
            "Incomplete JPEG for page {n}. Check free disk space"
        );
        rendered.push(TempPath::try_from_path(file)?);
    }
    for (i, file) in rendered.into_iter().enumerate() {
        if let Err(err) = file.persist_noclobber(&outputs[i]) {
            for saved in &outputs[..i] {
                let _ = fs::remove_file(saved);
            }
            return Err(err).with_context(|| format!("Could not save {}", outputs[i].display()));
        }
    }
    Ok(outputs)
}

// The image decoder reports its *output* color space (RGB even for CMYK).
// Read the source component count and JFIF print density from marker segments;
// never scan the compressed data or confuse EXIF thumbnails with the main image.
fn jpeg_properties(data: &[u8]) -> Result<(u8, bool, f32, f32)> {
    let mut rest = data.strip_prefix(&[0xff, 0xd8]).context("Not a JPEG")?;
    let (mut dx, mut dy) = (96.0, 96.0);
    let mut adobe = false;
    let mut components = 0;
    loop {
        ensure!(rest.first() == Some(&0xff), "Invalid JPEG marker");
        while rest.first() == Some(&0xff) {
            rest = &rest[1..];
        }
        let (&marker, body) = rest.split_first().context("Incomplete JPEG marker")?;
        if marker == 0xda {
            // Decoders may silently fill a missing scan with gray. Require EOI
            // after the first scan header, not in an embedded EXIF thumbnail.
            ensure!(
                body.ends_with(&[0xff, 0xd9]) || body.windows(2).any(|p| p == [0xff, 0xd9]),
                "Incomplete JPEG image data"
            );
            break;
        }
        ensure!(body.len() >= 2, "Incomplete JPEG segment");
        let len = u16::from_be_bytes([body[0], body[1]]) as usize;
        let segment = body.get(2..len).context("Invalid JPEG segment size")?;
        match marker {
            0xc0..=0xc2 if segment.len() >= 6 => {
                ensure!(segment[0] == 8, "Only 8-bit JPEGs are supported");
                components = segment[5];
            }
            0xe0 if segment.starts_with(b"JFIF\0") && segment.len() >= 12 => {
                let scale = match segment[7] {
                    1 => 1.0,
                    2 => 2.54,
                    _ => 0.0,
                };
                let x = u16::from_be_bytes([segment[8], segment[9]]) as f32 * scale;
                let y = u16::from_be_bytes([segment[10], segment[11]]) as f32 * scale;
                if x > 0.0 && y > 0.0 {
                    (dx, dy) = (x, y);
                }
            }
            0xee if segment.starts_with(b"Adobe") => adobe = true,
            _ => {}
        }
        rest = &body[len..];
    }
    ensure!(matches!(components, 1 | 3 | 4), "Unsupported JPEG encoding");
    Ok((components, adobe, dx, dy))
}

// PDF maps a unit square with its origin at bottom left.
fn placement(w: f32, h: f32, orientation: Orientation) -> (f32, f32, [f32; 6]) {
    use Orientation::*;
    match orientation {
        NoTransforms => (w, h, [w, 0., 0., h, 0., 0.]),
        FlipHorizontal => (w, h, [-w, 0., 0., h, w, 0.]),
        Rotate180 => (w, h, [-w, 0., 0., -h, w, h]),
        FlipVertical => (w, h, [w, 0., 0., -h, 0., h]),
        Rotate90FlipH => (h, w, [0., -w, -h, 0., h, w]),
        Rotate90 => (h, w, [0., -w, h, 0., 0., w]),
        Rotate270FlipH => (h, w, [0., w, h, 0., 0., 0.]),
        Rotate270 => (h, w, [0., w, -h, 0., h, 0.]),
    }
}

fn add_jpeg(doc: &mut Document, parent: lopdf::ObjectId, bytes: Vec<u8>) -> Result<Object> {
    let (components, adobe, dx, dy) = jpeg_properties(&bytes)?;
    let mut decoder = JpegDecoder::new(Cursor::new(&bytes))?;
    let (width, height) = decoder.dimensions();
    ensure!(
        u64::from(width) * u64::from(height) <= MAX_PIXELS,
        "JPEG exceeds 64 megapixels"
    );
    let orientation = decoder.orientation()?;
    // Validate the compressed data before embedding it. Only one image is decoded at a time.
    let decoded_len = decoder.total_bytes() as usize;
    decoder.read_image(&mut vec![0; decoded_len])?;
    let colors = match components {
        1 => "DeviceGray",
        4 => "DeviceCMYK",
        _ => "DeviceRGB",
    };
    let mut dict = dictionary! {
        "Type" => "XObject", "Subtype" => "Image", "Filter" => "DCTDecode",
        "Width" => width, "Height" => height, "ColorSpace" => colors, "BitsPerComponent" => 8,
    };
    if components == 4 && adobe {
        // Adobe CMYK JPEGs store inverted samples.
        dict.set(
            "Decode",
            [1, 0]
                .repeat(4)
                .into_iter()
                .map(Object::from)
                .collect::<Vec<_>>(),
        );
    }
    let image = doc.add_object(Stream::new(dict, bytes));
    let (w, h) = (width as f32 * 72.0 / dx, height as f32 * 72.0 / dy);
    let scale = (14_400.0 / w.max(h)).min(1.0);
    let (w, h, [a, b, c, d, e, f]) = placement(w * scale, h * scale, orientation);
    let commands = format!("q\n{a} {b} {c} {d} {e} {f} cm\n/Photo Do\nQ\n");
    let contents = doc.add_object(Stream::new(dictionary! {}, commands.into_bytes()));
    let page = doc.add_object(dictionary! {
        "Type" => "Page", "Parent" => parent, "Contents" => contents,
        "Resources" => dictionary! { "XObject" => dictionary! { "Photo" => image } },
        "MediaBox" => vec![0.into(), 0.into(), w.into(), h.into()],
    });
    Ok(page.into())
}

/// Make one page per JPEG, in the given order. Default print density is 96 DPI.
pub fn jpg_to_pdf(inputs: &[PathBuf], output: &Path) -> Result<()> {
    ensure!(
        (1..=MAX_PAGES).contains(&inputs.len()),
        "Select 1 to {MAX_PAGES} JPEGs"
    );
    ensure!(
        !output.try_exists()?,
        "File already exists: {}",
        output.display()
    );
    let mut doc = Document::with_version("1.5");
    let pages = doc.new_object_id();
    let mut kids = Vec::with_capacity(inputs.len());
    let mut size = 0;
    for file in inputs {
        let info = file
            .metadata()
            .with_context(|| format!("Cannot open {}", file.display()))?;
        ensure!(
            info.is_file() && info.len() <= 128 << 20,
            "Expected a JPEG of at most 128 MiB: {}",
            file.display()
        );
        size += info.len();
        ensure!(size <= 512 << 20, "Choose at most 512 MiB of JPEGs per PDF");
        kids.push(
            add_jpeg(&mut doc, pages, fs::read(file)?)
                .with_context(|| format!("Cannot import {}", file.display()))?,
        );
    }
    doc.set_object(
        pages,
        dictionary! {
            "Type" => "Pages", "Count" => kids.len() as u32, "Kids" => kids,
        },
    );
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
    doc.trailer.set("Root", catalog);
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut tmp = NamedTempFile::new_in(parent)?;
    doc.save_to(tmp.as_file_mut())?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(output)
        .with_context(|| format!("Could not save {}", output.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::jpeg::{JpegEncoder, PixelDensity};
    use image::{ExtendedColorType, ImageEncoder};

    fn photo(path: &Path, rotated: bool) -> Result<()> {
        let mut bytes = Vec::new();
        let mut encoder = JpegEncoder::new(&mut bytes);
        encoder.set_pixel_density(PixelDensity::dpi(144));
        if rotated {
            // Little-endian TIFF with orientation 6 (phone held in portrait).
            encoder.set_exif_metadata(
                b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0".to_vec(),
            )?;
            encoder.encode(&[73; 144 * 72], 144, 72, ExtendedColorType::L8)?;
        } else {
            encoder.encode(
                &[240, 18, 5].repeat(144 * 72),
                144,
                72,
                ExtendedColorType::Rgb8,
            )?;
        }
        fs::write(path, bytes)?;
        Ok(())
    }

    #[test]
    fn preserves_jpeg_bytes_order_density_and_orientation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let inputs = [dir.path().join("z.jpg"), dir.path().join("a.jpg")];
        photo(&inputs[0], true)?;
        photo(&inputs[1], false)?;
        let pdf = dir.path().join("album.pdf");
        jpg_to_pdf(&inputs, &pdf)?;
        let doc = Document::load(&pdf)?;
        assert_eq!(doc.get_pages().len(), inputs.len());
        for (i, id) in doc.page_iter().enumerate() {
            let pics = doc.get_page_images(id)?;
            assert_eq!(pics.len(), 1);
            assert_eq!(pics[0].content, fs::read(&inputs[i])?);
            let media = doc.get_dictionary(id)?.get(b"MediaBox")?.as_array()?;
            assert_eq!(
                (media[2].as_float()?, media[3].as_float()?),
                [(36., 72.), (72., 36.)][i]
            );
        }
        assert!(jpg_to_pdf(&inputs, &pdf).is_err());
        assert_eq!(Document::load(&pdf)?.get_pages().len(), 2);
        Ok(())
    }

    #[test]
    fn failures_leave_original_and_no_partial_document() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pdf = dir.path().join("album.pdf");
        let good = dir.path().join("valid.jpg");
        let bad = dir.path().join("truncated.jpg");
        photo(&good, false)?;
        fs::write(&bad, [0xff, 0xd8, 0xff, 0xe0, 0, 1])?;
        let original = fs::read(&good)?;
        assert!(jpg_to_pdf(&[], &pdf).is_err());
        assert!(jpg_to_pdf(&[good.clone(), bad.clone()], &pdf).is_err());
        fs::write(&bad, &original[..original.len() - 2])?;
        assert!(jpg_to_pdf(&[bad], &pdf).is_err());
        assert!(!pdf.exists());
        assert!(jpg_to_pdf(std::slice::from_ref(&good), &good).is_err());
        assert_eq!(fs::read(&good)?, original);
        for dpi in [0, 35, 601, u32::MAX] {
            assert!(pdf_to_jpg(&good, dir.path(), dpi).is_err());
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires Poppler pdfinfo and pdftoppm on PATH"]
    fn poppler_round_trip_and_name_collisions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pdf = dir.path().join("-my album.pdf");
        let out = dir.path().join("result");
        let rgb = dir.path().join("rgb.jpg");
        let gray = dir.path().join("gray.jpg");
        photo(&rgb, false)?;
        photo(&gray, true)?;
        let mut list = vec![rgb; 10];
        list[9] = gray;
        jpg_to_pdf(&list, &pdf)?;
        fs::create_dir(&out)?;
        fs::write(out.join("page-0010.jpg"), b"keep")?;
        assert!(pdf_to_jpg(&pdf, &out, 144).is_err());
        assert_eq!(fs::read(out.join("page-0010.jpg"))?, b"keep");
        assert!(!out.join("page-0001.jpg").exists());

        let jpgs = pdf_to_jpg(&pdf, &out.join("fresh"), 144)?;
        assert_eq!(jpgs.len(), 10);
        assert_eq!(image::image_dimensions(&jpgs[0])?, (144, 72));
        assert_eq!(image::image_dimensions(&jpgs[9])?, (72, 144));
        assert!(image::open(&jpgs[0])?.to_rgb8().get_pixel(45, 29)[0] > 215);
        Ok(())
    }
}

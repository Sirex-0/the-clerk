//! Local, bounded thumbnails for the page organizer. Rendering never writes
//! to the selected file or creates user-visible output files.

use std::{
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Seek, Write},
    path::{absolute, Path},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{ensure, Context, Result};
use tempfile::{tempfile, NamedTempFile};

pub const MAX_BATCH_PAGES: usize = 128;
pub const MIN_EDGE: u32 = 32;
pub const MAX_EDGE: u32 = 384;
pub const MAX_CANVAS_EDGE: u32 = 1024;
const MAX_INPUT_BYTES: u64 = 128 * 1024 * 1024;
const MAX_DIAGNOSTICS: u64 = 128 * 1024;
const MAX_INFO_BYTES: u64 = 128 * 1024;
const MAX_HEADER_LINE: u64 = 128;
const BATCH_TIMEOUT: Duration = Duration::from_secs(120);
const PROCESS_TIMEOUT: Duration = Duration::from_secs(35);

#[derive(Debug)]
pub struct Thumbnail {
    pub page: u32,
    pub width: u32,
    pub height: u32,
    /// Tightly packed, unpremultiplied RGBA, top to bottom.
    pub rgba: Vec<u8>,
}

/// Read the number of pages without rasterizing them.
pub fn page_count(input: &Path) -> Result<u32> {
    check_source(input)?;
    count(&absolute(input)?, Instant::now() + PROCESS_TIMEOUT)
}

/// Render every page in original order (up to MAX_BATCH_PAGES page previews).
pub fn render(input: &Path, edge: u32) -> Result<Vec<Thumbnail>> {
    render_pages(input, edge, &[])
}

/// Render distinct, one-based page numbers in the specified order. An empty
/// list requests the entire document. Use small batches for a long document.
pub fn render_pages(input: &Path, edge: u32, pages: &[u32]) -> Result<Vec<Thumbnail>> {
    ensure!(
        (MIN_EDGE..=MAX_EDGE).contains(&edge),
        "Choose a thumbnail size from {MIN_EDGE} to {MAX_EDGE} pixels"
    );
    ensure!(
        pages.len() <= MAX_BATCH_PAGES,
        "Preview up to {MAX_BATCH_PAGES} pages per batch"
    );
    Ok(render_selection(input, edge, pages, None)?.1)
}

/// Render a single document-canvas page at a larger, still bounded size.
/// The page count and raster come from the same temporary snapshot.
pub fn render_canvas_page(input: &Path, page: u32, edge: u32) -> Result<(u32, Thumbnail)> {
    ensure!(page > 0, "Choose a page number starting at 1");
    ensure!(
        (MIN_EDGE..=MAX_CANVAS_EDGE).contains(&edge),
        "Choose a page preview size from {MIN_EDGE} to {MAX_CANVAS_EDGE} pixels"
    );
    let (count, mut images) = render_selection(input, edge, &[], Some(page))?;
    Ok((count, images.pop().context("Missing PDF page preview")?))
}

fn render_selection(
    input: &Path,
    edge: u32,
    pages: &[u32],
    canvas_page: Option<u32>,
) -> Result<(u32, Vec<Thumbnail>)> {
    check_source(input)?;
    let until = Instant::now() + BATCH_TIMEOUT;
    // Count and render a single private snapshot; the source might be moved
    // or rewritten by another program while the previews are loading.
    let mut source = File::open(input)?.take(MAX_INPUT_BYTES + 1);
    let mut snapshot = NamedTempFile::new()?;
    ensure!(
        io::copy(&mut source, &mut snapshot)? <= MAX_INPUT_BYTES,
        "Page previews support PDFs up to 128 MiB"
    );
    snapshot.as_file_mut().flush()?;
    let path = absolute(snapshot.path())?;
    let count = count(&path, until)?;
    let work = if let Some(requested) = canvas_page {
        vec![(requested.min(count), 0)]
    } else {
        work_list(count, pages)?
    };
    let mut ordered: Vec<Option<Thumbnail>> =
        std::iter::repeat_with(|| None).take(work.len()).collect();
    let limit = edge + 1; // Poppler may round the scaled edge up by one pixel.

    // Render contiguous ranges in one process to avoid reopening the PDF for
    // every page, but do not render unrequested gaps in sparse selections.
    let mut i = 0;
    while i < work.len() {
        let mut end = i + 1;
        while end < work.len() && work[end - 1].0.checked_add(1) == Some(work[end].0) {
            end += 1;
        }
        let batch = &work[i..end];
        let cap = batch.len() as u64 * (u64::from(limit).pow(2) * 3 + 3 * MAX_HEADER_LINE);
        let mut file = BufReader::new(poppler(
            crate::local_tools::command("pdftoppm")
                .args(["-cropbox", "-scale-to"])
                .arg(edge.to_string())
                // Even unexpected geometry cannot generate an unbounded
                // raster. Reject images that touch this defensive clip.
                .arg("-W")
                .arg((limit + 1).to_string())
                .arg("-H")
                .arg((limit + 1).to_string())
                .arg("-f")
                .arg(batch[0].0.to_string())
                .arg("-l")
                .arg(batch[batch.len() - 1].0.to_string())
                .arg(&path),
            cap,
            until,
        )?);
        for &(page, original_index) in batch {
            ordered[original_index] = Some(
                read_ppm(&mut file, page, limit)
                    .with_context(|| format!("Cannot read the preview for PDF page {page}"))?,
            );
        }
        ensure!(
            file.fill_buf()?.is_empty(),
            "Unexpected extra PDF page previews"
        );
        i = end;
    }
    let images = ordered
        .into_iter()
        .map(|image| image.context("Missing PDF page preview"))
        .collect::<Result<_>>()?;
    Ok((count, images))
}

fn check_source(input: &Path) -> Result<()> {
    let metadata =
        fs::metadata(input).with_context(|| format!("Cannot open PDF: {}", input.display()))?;
    ensure!(metadata.is_file(), "Choose a PDF file");
    ensure!(
        metadata.len() <= MAX_INPUT_BYTES,
        "Page previews support PDFs up to 128 MiB"
    );
    Ok(())
}

fn work_list(count: u32, pages: &[u32]) -> Result<Vec<(u32, usize)>> {
    if pages.is_empty() {
        ensure!(
            count as usize <= MAX_BATCH_PAGES,
            "This PDF has {count} pages; preview up to {MAX_BATCH_PAGES} at a time"
        );
        return Ok((1..=count).enumerate().map(|(i, n)| (n, i)).collect());
    }
    let mut sorted: Vec<_> = pages.iter().enumerate().map(|(i, &n)| (n, i)).collect();
    sorted.sort_unstable_by_key(|&(n, _)| n);
    ensure!(
        sorted.iter().all(|&(n, _)| (1..=count).contains(&n)),
        "Choose PDF pages from 1 to {count}"
    );
    ensure!(
        sorted.windows(2).all(|p| p[0].0 != p[1].0),
        "A page can only appear once in a preview batch"
    );
    Ok(sorted)
}

fn count(path: &Path, until: Instant) -> Result<u32> {
    let mut file = poppler(
        crate::local_tools::command("pdfinfo")
            .args(["-f", "1", "-l", "1"])
            .arg(path),
        MAX_INFO_BYTES,
        until,
    )?;
    let mut output = Vec::new();
    file.read_to_end(&mut output)?;
    // Metadata may contain non-UTF-8 bytes or embedded newlines. Poppler's
    // real diagnostics follow the metadata and use ASCII keys in C locale.
    let output = String::from_utf8_lossy(&output);
    let (_, fields) = output
        .rsplit_once("\nPages:")
        .or_else(|| output.strip_prefix("Pages:").map(|fields| ("", fields)))
        .context("Cannot determine PDF page count")?;
    let count: u32 = fields
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .parse()
        .context("Invalid PDF page count")?;
    ensure!(count > 0, "This PDF has no pages");
    ensure!(
        fields
            .lines()
            .find_map(|line| line.strip_prefix("Encrypted:"))
            .and_then(|value| value.split_whitespace().next())
            != Some("yes"),
        "Unlock this PDF before opening the page organizer"
    );
    Ok(count)
}

fn poppler(cmd: &mut Command, max_output: u64, deadline: Instant) -> Result<File> {
    let tool = cmd.get_program().to_string_lossy().into_owned();
    let until = deadline.min(Instant::now() + PROCESS_TIMEOUT);
    ensure!(Instant::now() < until, "Page preview timed out");
    let mut stdout = tempfile()?;
    let stderr = tempfile()?;
    #[cfg(windows)]
    {
        // Do not flash a console window every time the organizer opens.
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?)
        .spawn()
        .with_context(|| {
            format!("Could not run {tool}. Install Poppler and add its bin folder to PATH")
        })?;
    let result = (|| -> Result<()> {
        loop {
            let status = child.try_wait()?;
            ensure!(
                stdout.metadata()?.len() <= max_output
                    && stderr.metadata()?.len() <= MAX_DIAGNOSTICS,
                "PDF preview output exceeds its size limit"
            );
            if let Some(status) = status {
                ensure!(
                    status.success(),
                    "{tool} could not read this PDF. It may be damaged or password-protected"
                );
                return Ok(());
            }
            ensure!(Instant::now() < until, "Page preview timed out");
            thread::sleep(Duration::from_millis(20));
        }
    })();
    if let Err(err) = result {
        let _ = child.kill();
        let _ = child.wait();
        return Err(err);
    }
    // Converter diagnostics can contain private PDF content; do not echo them.
    stdout.rewind()?;
    Ok(stdout)
}

/// Poppler emits concatenated raw RGB (P6) images on stdout. Parse an exact
/// header and byte count for each image before allocating the RGBA texture.
fn read_ppm(input: &mut impl BufRead, page: u32, limit: u32) -> Result<Thumbnail> {
    let mut line = String::new();
    let mut read_line = |value: &mut String| -> Result<()> {
        value.clear();
        (&mut *input).take(MAX_HEADER_LINE).read_line(value)?;
        ensure!(value.ends_with('\n'), "Incomplete PPM image header");
        Ok(())
    };
    read_line(&mut line)?;
    ensure!(line.trim_end() == "P6", "Expected a raw RGB page preview");
    read_line(&mut line)?;
    let mut dimensions = line.split_whitespace();
    let width: u32 = dimensions
        .next()
        .context("Missing preview width")?
        .parse()?;
    let height: u32 = dimensions
        .next()
        .context("Missing preview height")?
        .parse()?;
    ensure!(
        dimensions.next().is_none()
            && (1..=limit).contains(&width)
            && (1..=limit).contains(&height),
        "Invalid preview dimensions"
    );
    read_line(&mut line)?;
    ensure!(line.trim_end() == "255", "Expected 8-bit RGB page previews");
    let count = width as usize * height as usize;
    let mut rgb = vec![0; count * 3];
    input.read_exact(&mut rgb)?;
    let mut rgba = Vec::with_capacity(count * 4);
    for pixel in rgb.as_chunks::<3>().0 {
        rgba.extend_from_slice(pixel);
        rgba.push(255);
    }
    Ok(Thumbnail {
        page,
        width,
        height,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::{dictionary, Document, Object, Stream};

    #[test]
    fn canvas_renders_one_sharp_page_without_raising_thumbnail_cap() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("canvas preview.pdf");
        fixture(&input)?;
        assert!(render_pages(&input, MAX_CANVAS_EDGE, &[2]).is_err());
        assert!(render_canvas_page(&input, 0, MAX_CANVAS_EDGE).is_err());
        assert!(render_canvas_page(&input, 2, MAX_CANVAS_EDGE + 1).is_err());
        if Command::new("pdftoppm").arg("-v").output().is_err()
            || Command::new("pdfinfo").arg("-v").output().is_err()
        {
            return Ok(());
        }
        let original = fs::read(&input)?;
        let (count, raster) = render_canvas_page(&input, 4, MAX_CANVAS_EDGE)?;
        assert_eq!((count, raster.page), (3, 3));
        assert_eq!(raster.width, MAX_CANVAS_EDGE);
        assert_eq!(raster.height, MAX_CANVAS_EDGE / 2);
        assert_eq!(
            &raster.rgba[raster.rgba.len() / 2..][..4],
            &[0, 0, 255, 255]
        );
        assert_eq!(fs::read(&input)?, original);
        Ok(())
    }

    fn fixture(path: &Path) -> Result<()> {
        let mut doc = Document::with_version("1.7");
        let root = doc.new_object_id();
        let mut kids = Vec::new();
        for (index, color) in ["1 0 0", "0 1 0", "0 0 1"].into_iter().enumerate() {
            let contents = format!("{color} rg 0 0 200 100 re f\n");
            let stream = doc.add_object(Stream::new(dictionary! {}, contents.into_bytes()));
            let mut page = dictionary! {
                "Type" => "Page", "Parent" => root, "Contents" => stream
            };
            if index == 1 {
                page.set("CropBox", vec![10.into(), 10.into(), 70.into(), 90.into()]);
                page.set("Rotate", 90);
            }
            kids.push(Object::Reference(doc.add_object(page)));
        }
        doc.set_object(
            root,
            dictionary! {
                "Type" => "Pages", "Kids" => kids, "Count" => 3,
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 100.into()],
                "Resources" => dictionary! {},
            },
        );
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => root });
        doc.trailer.set("Root", catalog);
        doc.save(path)?;
        Ok(())
    }

    #[test]
    fn batches_in_requested_order_and_rejects_invalid_selections() -> Result<()> {
        assert_eq!(work_list(4, &[4, 1, 3])?, [(1, 1), (3, 2), (4, 0)]);
        assert_eq!(work_list(3, &[])?, [(1, 0), (2, 1), (3, 2)]);
        assert!(work_list(MAX_BATCH_PAGES as u32 + 1, &[]).is_err());
        assert_eq!(work_list(950, &[950, 1])?, [(1, 1), (950, 0)]);
        for pages in [&[1, 1][..], &[0], &[4]] {
            assert!(work_list(3, pages).is_err());
        }
        Ok(())
    }

    #[test]
    fn ppm_parser_handles_concatenated_images_and_rejects_unbounded_sizes() -> Result<()> {
        let sample = b"P6\n1 1\n255\n\x20\x0a\xffP6\n1 1\n255\n\xaa\xbb\xcc";
        let mut buffer: &[u8] = sample;
        assert_eq!(read_ppm(&mut buffer, 1, 64)?.rgba, [32, 10, 255, 255]);
        assert_eq!(read_ppm(&mut buffer, 2, 64)?.rgba, [170, 187, 204, 255]);
        assert!(buffer.is_empty());
        for mut malformed in [
            b"P6\n900000 900000\n255\n".as_slice(),
            b"P6\n0 0\n255\n",
            b"P6\n1 1\n255\n\xff",
            b"P6\n1 1\n127\n\xff\xff\xff",
        ] {
            assert!(read_ppm(&mut malformed, 1, 64).is_err());
        }
        Ok(())
    }

    #[test]
    fn poppler_thumbnail_fixture_keeps_order_rotated_crop_and_pixels() -> Result<()> {
        if ["pdfinfo", "pdftoppm"]
            .iter()
            .any(|tool| Command::new(tool).arg("-v").output().is_err())
        {
            eprintln!("Skipping PDF rendering test; Poppler is not installed");
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("-preview δ.pdf");
        fixture(&file)?;
        let before = fs::read(&file)?;
        assert_eq!(page_count(&file)?, 3);
        let images = render(&file, 160)?;
        assert_eq!(images.len(), 3);
        assert_eq!(
            (images[0].page, images[0].width, images[0].height),
            (1, 160, 80)
        );
        assert_eq!(
            (images[1].page, images[1].width, images[1].height),
            (2, 160, 120)
        );
        assert_eq!(
            (images[2].page, images[2].width, images[2].height),
            (3, 160, 80)
        );
        let center = |image: &Thumbnail| {
            let pixel = 4 * ((image.height / 2) * image.width + image.width / 2) as usize;
            [
                image.rgba[pixel],
                image.rgba[pixel + 1],
                image.rgba[pixel + 2],
                image.rgba[pixel + 3],
            ]
        };
        assert_eq!(center(&images[0]), [255, 0, 0, 255]);
        assert_eq!(center(&images[1]), [0, 255, 0, 255]);
        assert_eq!(center(&images[2]), [0, 0, 255, 255]);
        let selected = render_pages(&file, 160, &[3, 1])?;
        assert_eq!(selected.iter().map(|t| t.page).collect::<Vec<_>>(), [3, 1]);
        assert_eq!(selected[0].rgba, images[2].rgba);
        assert_eq!(selected[1].rgba, images[0].rgba);
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);

        // The numbered previews identify the exact pages saved in the
        // corresponding thumbnail drag order, including box and rotation.
        let output = dir.path().join("reordered.pdf");
        crate::edit::select_pages(&file, &output, &[3, 2, 1])?;
        let reordered = render(&output, 160)?;
        assert_eq!(reordered.len(), images.len());
        for (actual, expected) in reordered.iter().zip(images.iter().rev()) {
            assert_eq!(
                (actual.width, actual.height),
                (expected.width, expected.height)
            );
            assert_eq!(actual.rgba, expected.rgba);
        }
        assert_eq!(fs::read(file)?, before);
        Ok(())
    }
}

//! In-process, read-only Windows PDF rendering, using Windows.Data.Pdf.
//! The caller must run this on its background preview worker, not the UI thread.

use std::io::Cursor;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use image::{ImageFormat, ImageReader, Limits, RgbaImage};
use windows::core::{Interface, PCWSTR};
use windows::Data::Pdf::{PdfDocument, PdfPageRenderOptions};
use windows::Foundation::{AsyncStatus, IAsyncInfo};
use windows::Graphics::Imaging::BitmapEncoder;
use windows::Storage::FileAccessMode;
use windows::Storage::Streams::{DataReader, IRandomAccessStream, InMemoryRandomAccessStream};
use windows::Win32::System::WinRT::{
    CreateRandomAccessStreamOnFile, RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED,
};
use windows::UI::Color;

const MAX_SOURCE: u64 = 128 * 1024 * 1024;
const MAX_EDGE: u32 = 1024;
const MAX_PNG: u64 = 12 * 1024 * 1024;
const WAIT_LIMIT: Duration = Duration::from_secs(10);

/// Returns (total pages, one RGBA preview). Requested pages are one-based and
/// clamp to the PDF's actual page count. No Poppler or extra installer needed.
pub(super) fn render(path: &Path, page: u32, edge: u32) -> Result<(u32, RgbaImage)> {
    ensure!(
        (1..=MAX_EDGE).contains(&edge),
        "PDF preview size is out of range"
    );
    let path = std::path::absolute(path).context("Cannot resolve the PDF path")?;
    let metadata = path.metadata().context("Cannot read the selected PDF")?;
    ensure!(
        metadata.is_file() && (1..=MAX_SOURCE).contains(&metadata.len()),
        "Windows preview supports local PDFs up to 128 MiB"
    );
    let mut wide = path.as_os_str().encode_wide().collect::<Vec<_>>();
    ensure!(!wide.contains(&0), "Invalid PDF path");
    wide.push(0);

    let _apartment = Apartment::initialize()?;
    let deadline = Instant::now() + WAIT_LIMIT;
    // SAFETY: wide is a fully qualified, NUL-terminated path that lives past the
    // call. The file is opened using the WinRT read-only access mode.
    let input: IRandomAccessStream = unsafe {
        CreateRandomAccessStreamOnFile(PCWSTR(wide.as_ptr()), FileAccessMode::Read.0 as u32)
    }
    .context("Windows could not open the PDF for preview")?;
    ensure!(
        (1..=MAX_SOURCE).contains(&input.Size()?),
        "PDF changed or exceeds the preview size limit"
    );
    let load =
        PdfDocument::LoadFromStreamAsync(&input).context("Windows could not read this PDF")?;
    wait_for(&load, deadline, "opening the PDF")?;
    let result = load.GetResults();
    let _ = load.Close();
    let pdf = result.context("Windows could not read this PDF. It may be locked or damaged")?;
    ensure!(!pdf.IsPasswordProtected()?, "Unlock the PDF to preview it");
    let count = pdf
        .PageCount()
        .context("Windows could not count the PDF pages")?;
    ensure!(count > 0, "The PDF has no pages");
    let page = pdf
        .GetPage(page.clamp(1, count) - 1)
        .context("Windows could not load this PDF page")?;
    let result = page_preview(&page, edge, deadline);
    let _ = page.Close();
    Ok((count, result?))
}

fn page_preview(
    page: &windows::Data::Pdf::PdfPage,
    edge: u32,
    deadline: Instant,
) -> Result<RgbaImage> {
    // WinRT's Size includes the crop/media boxes and rotation; do not apply
    // PDF /Rotate a second time or infer page aspect from the raw media box.
    let size = page.Size().context("Cannot read PDF page dimensions")?;
    let (width, height) = fit(size.Width, size.Height, edge)?;
    let options = PdfPageRenderOptions::new().context("Windows PDF render options unavailable")?;
    options.SetDestinationWidth(width)?;
    options.SetDestinationHeight(height)?;
    options.SetBackgroundColor(Color {
        A: 255,
        R: 255,
        G: 255,
        B: 255,
    })?;
    options.SetIsIgnoringHighContrast(true)?;
    options.SetBitmapEncoderId(BitmapEncoder::PngEncoderId()?)?;
    let raster = InMemoryRandomAccessStream::new()?;
    let action = page
        .RenderWithOptionsToStreamAsync(&raster, &options)
        .context("Windows could not start rendering this PDF page")?;
    wait_for(&action, deadline, "rendering the page")?;
    let result = action.GetResults();
    let _ = action.Close();
    result.context("Windows could not render this PDF page")?;

    let size = raster.Size()?;
    ensure!(
        (1..=MAX_PNG).contains(&size),
        "Windows produced an invalid or overlarge PDF preview"
    );
    let reader = DataReader::CreateDataReader(&raster.GetInputStreamAt(0)?)?;
    let load = reader.LoadAsync(size as u32)?;
    wait_for(&load, deadline, "reading the preview pixels")?;
    let result = load.GetResults();
    let _ = load.Close();
    ensure!(
        u64::from(result?) == size,
        "Windows returned an incomplete PDF preview"
    );
    let mut bytes = vec![0u8; size as usize];
    reader.ReadBytes(&mut bytes)?;
    reader.Close()?;
    raster.Close()?;

    let mut decoder = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_EDGE);
    limits.max_image_height = Some(MAX_EDGE);
    limits.max_alloc = Some(16 * 1024 * 1024);
    decoder.limits(limits);
    let image = decoder
        .decode()
        .context("Windows returned an invalid PDF preview image")?;
    ensure!(
        image.width() <= edge && image.height() <= edge,
        "Windows preview exceeded the requested dimensions"
    );
    Ok(image.into_rgba8())
}

fn fit(width: f32, height: f32, edge: u32) -> Result<(u32, u32)> {
    ensure!(
        width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0,
        "The PDF has invalid page dimensions"
    );
    let w = f64::from(width);
    let h = f64::from(height);
    let limit = f64::from(edge);
    let scale = limit / w.max(h);
    Ok((
        (w * scale).round().clamp(1.0, limit) as u32,
        (h * scale).round().clamp(1.0, limit) as u32,
    ))
}

fn wait_for(operation: &impl Interface, deadline: Instant, phase: &str) -> Result<()> {
    let info: IAsyncInfo = operation.cast()?;
    loop {
        match info.Status()? {
            AsyncStatus::Completed => return Ok(()),
            AsyncStatus::Started => {
                if Instant::now() >= deadline {
                    let _ = info.Cancel();
                    bail!("Windows PDF preview timed out while {phase}");
                }
                thread::sleep(Duration::from_millis(15));
            }
            _ => {
                let error = info.ErrorCode()?.ok();
                let _ = info.Close();
                error.with_context(|| format!("Windows PDF preview failed while {phase}. The PDF may be locked or damaged"))?;
                bail!("Windows PDF preview was canceled while {phase}");
            }
        }
    }
}

struct Apartment;
impl Apartment {
    fn initialize() -> Result<Self> {
        // SAFETY: The preview worker uses its own MTA. A successful call,
        // including S_FALSE, is balanced on this same thread by Drop.
        unsafe { RoInitialize(RO_INIT_MULTITHREADED) }
            .context("Windows PDF rendering is not available")?;
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: See initialize; the guard is local to the worker.
        unsafe { RoUninitialize() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::{dictionary, Document, Stream};

    #[test]
    fn fit_validates_aspect_and_degenerate_boxes() -> Result<()> {
        assert_eq!(fit(612.0, 792.0, 720)?, (556, 720));
        assert_eq!(fit(792.0, 612.0, 720)?, (720, 556));
        assert_eq!(fit(80_000.0, 0.002, 720)?, (720, 1));
        assert!(fit(f32::NAN, 1.0, 720).is_err());
        assert!(fit(0.0, 1.0, 720).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires the native Windows desktop PDF runtime"]
    fn renders_and_clamps_two_pages_with_rotation() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("Preview smoke ü.pdf");
        let mut doc = Document::with_version("1.7");
        doc.reference_table.cross_reference_type = lopdf::xref::XrefType::CrossReferenceTable;
        let parent = doc.new_object_id();
        let content = doc.add_object(Stream::new(
            dictionary! {},
            b"1 0 0 rg 25 40 100 120 re f\n".to_vec(),
        ));
        let mut pages = Vec::new();
        for rotate in [0, 90] {
            let page = doc.add_object(dictionary! {
                "Type" => "Page", "Parent" => parent, "Contents" => content,
                "Resources" => dictionary! {}, "Rotate" => rotate,
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 300.into()],
            });
            pages.push(page.into());
        }
        doc.set_object(
            parent,
            dictionary! { "Type" => "Pages", "Kids" => pages, "Count" => 2 },
        );
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => parent });
        doc.trailer.set("Root", catalog);
        doc.save(&path)?;
        let (count, portrait) = render(&path, 1, 240)?;
        let (_, landscape) = render(&path, 99, 240)?;
        assert_eq!(count, 2);
        assert_eq!(portrait.dimensions(), (160, 240));
        assert_eq!(landscape.dimensions(), (240, 160));
        assert!(portrait.pixels().any(|p| p.0[0] > 180 && p.0[1] < 80));
        Ok(())
    }
}

//! Compare visible PDF pages. The output is an offline HTML file with inert
//! thumbnails and a map of visible differences, not a PDF object comparison.
use std::{
    collections::hash_map::DefaultHasher,
    fs::File,
    hash::Hasher,
    io::{BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{ensure, Context, Result};
use image::{codecs::jpeg::JpegEncoder, imageops, ImageFormat, ImageReader, Limits, Rgb, RgbImage};
use tempfile::NamedTempFile;

use crate::images::pdf_to_jpg;

const DPI: u32 = 72;
const CHANGE_THRESHOLD: u8 = 16;
const PREVIEW_SIDE: u32 = 560;
const PREVIEW_BUDGET: usize = 18 * 1024 * 1024;
const EXACT_SIZE_LIMIT: u32 = 65_500;

struct Page {
    path: PathBuf,
    fingerprint: u64,
}

impl Page {
    fn open(path: PathBuf) -> Result<Self> {
        let mut file = File::open(&path)?;
        let mut hash = DefaultHasher::new();
        let mut buf = [0u8; 16_384];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hash.write(&buf[..n]);
        }
        Ok(Self {
            path,
            fingerprint: hash.finish(),
        })
    }

    fn decode(&self) -> Result<RgbImage> {
        let mut reader =
            ImageReader::with_format(BufReader::new(File::open(&self.path)?), ImageFormat::Jpeg);
        let mut limits = Limits::default();
        limits.max_image_width = Some(EXACT_SIZE_LIMIT);
        limits.max_image_height = Some(EXACT_SIZE_LIMIT);
        limits.max_alloc = Some(210 * 1024 * 1024);
        reader.limits(limits);
        Ok(reader
            .decode()
            .context("Could not read the rendered PDF page")?
            .into_rgb8())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Pair {
    left: Option<usize>,
    right: Option<usize>,
}

fn align(left: &[u64], right: &[u64]) -> Vec<Pair> {
    // Exact rendered-page matches anchor the page sequence. A longest common
    // subsequence prevents a single insertion/deletion from shifting all of
    // the later comparisons. Unmatched spans pair positionally.
    let cols = right.len() + 1;
    let mut lengths = vec![0_u16; (left.len() + 1) * cols];
    for i in (0..left.len()).rev() {
        for j in (0..right.len()).rev() {
            let idx = i * cols + j;
            lengths[idx] = if left[i] == right[j] {
                1 + lengths[idx + cols + 1]
            } else {
                lengths[idx + cols].max(lengths[idx + 1])
            };
        }
    }
    let mut out = Vec::new();
    let mut l = 0;
    let mut r = 0;
    let mut i = 0;
    let mut j = 0;
    let mut add_span = |ls: std::ops::Range<usize>, rs: std::ops::Range<usize>| {
        let len = ls.len().max(rs.len());
        for n in 0..len {
            out.push(Pair {
                left: (n < ls.len()).then_some(ls.start + n),
                right: (n < rs.len()).then_some(rs.start + n),
            });
        }
    };
    // Process the matches and the final tail with the same span builder.
    let mut spans = Vec::new();
    while i < left.len() && j < right.len() {
        let idx = i * cols + j;
        if left[i] == right[j] {
            spans.push((l..i, r..j));
            spans.push((i..i + 1, j..j + 1));
            i += 1;
            j += 1;
            l = i;
            r = j;
        } else if lengths[idx + cols] > lengths[idx + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    spans.push((l..left.len(), r..right.len()));
    for (ls, rs) in spans {
        add_span(ls, rs);
    }
    out
}

fn exact_match(left: &Page, right: &Page) -> Result<bool> {
    if left.fingerprint != right.fingerprint {
        return Ok(false);
    }
    let mut l = BufReader::new(File::open(&left.path)?);
    let mut r = BufReader::new(File::open(&right.path)?);
    // Confirm the bytes to avoid treating a hash collision as identical.
    loop {
        use std::io::BufRead;
        let left = l.fill_buf()?;
        let right = r.fill_buf()?;
        if left.is_empty() || right.is_empty() {
            return Ok(left.is_empty() && right.is_empty());
        }
        let n = left.len().min(right.len());
        if left[..n] != right[..n] {
            return Ok(false);
        }
        l.consume(n);
        r.consume(n);
    }
}

fn pixels_differ(a: &[u8], b: &[u8]) -> bool {
    a.iter()
        .zip(b)
        .any(|(&a, &b)| a.abs_diff(b) > CHANGE_THRESHOLD)
}

#[derive(Debug, PartialEq, Eq)]
struct Delta {
    changed: u64,
    area: u64,
    left_size: (u32, u32),
    right_size: (u32, u32),
}

impl Delta {
    fn analyze(a: &RgbImage, b: &RgbImage) -> Self {
        let (aw, ah) = a.dimensions();
        let (bw, bh) = b.dimensions();
        let overlap = u64::from(aw.min(bw)) * u64::from(ah.min(bh));
        let area = u64::from(aw) * u64::from(ah) + u64::from(bw) * u64::from(bh) - overlap;
        // Count pixels outside one page as changed, even if the extension is white.
        let mut changed = area - overlap;
        for (l, r) in a.rows().zip(b.rows()) {
            changed += l.zip(r).filter(|(x, y)| pixels_differ(&x.0, &y.0)).count() as u64;
        }
        Self {
            changed,
            area,
            left_size: (aw, ah),
            right_size: (bw, bh),
        }
    }

    fn same(&self) -> bool {
        self.changed == 0 && self.left_size == self.right_size
    }

    fn rate(&self) -> String {
        let percent = 100.0 * self.changed as f64 / self.area as f64;
        if self.changed > 0 && percent < 0.01 {
            "<0.01%".into()
        } else {
            format!("{percent:.2}%")
        }
    }
}

// Preserve the aspect ratio without upscaling small pages.
fn scaled_size(w: u32, h: u32) -> (u32, u32) {
    let longest = w.max(h);
    if longest <= PREVIEW_SIDE {
        (w, h)
    } else {
        (
            (w * PREVIEW_SIDE / longest).max(1),
            (h * PREVIEW_SIDE / longest).max(1),
        )
    }
}

fn thumb(page: &RgbImage) -> RgbImage {
    let (w, h) = scaled_size(page.width(), page.height());
    imageops::thumbnail(page, w, h)
}

fn diff_map(left: &RgbImage, right: &RgbImage) -> RgbImage {
    let width = left.width().max(right.width());
    let height = left.height().max(right.height());
    let (w, h) = scaled_size(width, height);
    let mut map = RgbImage::from_fn(w, h, |x, y| {
        let (x0, y0) = (x * width / w, y * height / h);
        let sample = left
            .get_pixel_checked(x0, y0)
            .or_else(|| right.get_pixel_checked(x0, y0));
        if let Some(pixel) = sample {
            let [r, g, b] = pixel.0.map(u16::from);
            let gray = (r * 30 + g * 59 + b * 11) / 100;
            let faded = 174 + gray / 4;
            Rgb([faded as u8; 3])
        } else {
            Rgb([245, 247, 251])
        }
    });
    // Mark a thumbnail cell when *any* original pixel within it changed.
    // Walk only the two pages' union, not their bounding rectangle: a very
    // wide and a very tall page could enclose billions of non-page pixels.
    let mut left_rows = left.rows();
    let mut right_rows = right.rows();
    for sy in 0..height {
        let dy = ((sy + 1) * h - 1) / height;
        let current_width =
            (if sy < left.height() { left.width() } else { 0 }).max(if sy < right.height() {
                right.width()
            } else {
                0
            });
        let mut l = left_rows.next().into_iter().flatten();
        let mut r = right_rows.next().into_iter().flatten();
        for sx in 0..current_width {
            let matches = match (l.next(), r.next()) {
                (Some(l), Some(r)) => !pixels_differ(&l.0, &r.0),
                _ => false, // Within current_width, at least one exists.
            };
            if !matches {
                let dx = ((sx + 1) * w - 1) / width;
                map.put_pixel(dx, dy, Rgb([213, 20, 93]));
            }
        }
    }
    map
}

struct Preview {
    data: Vec<u8>,
    width: u32,
    height: u32,
}

impl Preview {
    fn new(image: &RgbImage) -> Result<Self> {
        let mut data = Vec::new();
        JpegEncoder::new_with_quality(&mut data, 84).encode_image(image)?;
        Ok(Self {
            data,
            width: image.width(),
            height: image.height(),
        })
    }
}

type Previews = [Option<Preview>; 3];

fn previews(
    left: Option<&RgbImage>,
    right: Option<&RgbImage>,
    budget: &mut usize,
) -> Result<Previews> {
    let mut out = [None, None, None];
    if *budget == 0 {
        return Ok(out);
    }
    out[0] = left.map(|p| Preview::new(&thumb(p))).transpose()?;
    out[1] = right.map(|p| Preview::new(&thumb(p))).transpose()?;
    if let (Some(l), Some(r)) = (left, right) {
        out[2] = Some(Preview::new(&diff_map(l, r))?);
    }
    let size: usize = out.iter().flatten().map(|p| p.data.len()).sum();
    if size > *budget {
        *budget = 0;
        return Ok([None, None, None]);
    }
    *budget -= size;
    Ok(out)
}

enum Status {
    Same,
    Changed(Delta),
    Added,
    Removed,
}

impl Status {
    fn name(&self) -> &'static str {
        match self {
            Self::Same => "No visible change",
            Self::Changed(_) => "Changed",
            Self::Added => "Added",
            Self::Removed => "Removed",
        }
    }
    fn class(&self) -> &'static str {
        match self {
            Self::Same => "same",
            Self::Changed(_) => "changed",
            Self::Added => "added",
            Self::Removed => "removed",
        }
    }
}

struct ReportItem {
    pair: Pair,
    status: Status,
    previews: Previews,
}

/// Compare visible pages using local Poppler and write one self-contained HTML
/// report. This does not inspect semantic changes (metadata, tags, etc.).
pub fn compare(left: &Path, right: &Path, output: &Path) -> Result<()> {
    ensure!(
        !output.try_exists()?,
        "Output already exists: {}",
        output.display()
    );
    ensure!(left.is_file() && right.is_file(), "Choose two PDF files");
    let dir = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file =
        NamedTempFile::new_in(dir).context("Could not create the report in the selected folder")?;
    let staging = tempfile::tempdir()?;
    let raster = |input, name| -> Result<Vec<Page>> {
        pdf_to_jpg(input, &staging.path().join(name), DPI)?
            .into_iter()
            .map(Page::open)
            .collect()
    };
    let l = raster(left, "before").context("Could not render the first PDF")?;
    let r = raster(right, "after").context("Could not render the second PDF")?;
    let hashes = |pages: &[Page]| pages.iter().map(|p| p.fingerprint).collect::<Vec<_>>();
    let pairs = align(&hashes(&l), &hashes(&r));
    let mut items = Vec::with_capacity(pairs.len());
    let mut budget = PREVIEW_BUDGET;
    for pair in pairs {
        let mut scanned = || -> Result<(Status, Previews)> {
            let lp = pair.left.map(|i| &l[i]);
            let rp = pair.right.map(|i| &r[i]);
            if let (Some(l), Some(r)) = (lp, rp) {
                if exact_match(l, r)? {
                    return Ok((Status::Same, [None, None, None]));
                }
            }
            let l = lp
                .filter(|_| rp.is_some() || budget > 0)
                .map(Page::decode)
                .transpose()?;
            let r = rp
                .filter(|_| lp.is_some() || budget > 0)
                .map(Page::decode)
                .transpose()?;
            let status = match (&l, &r) {
                (Some(l), Some(r)) => {
                    let delta = Delta::analyze(l, r);
                    if delta.same() {
                        return Ok((Status::Same, [None, None, None]));
                    }
                    Status::Changed(delta)
                }
                _ if lp.is_some() => Status::Removed,
                _ => Status::Added,
            };
            let images = previews(l.as_ref(), r.as_ref(), &mut budget)?;
            Ok((status, images))
        };
        let (status, previews) = scanned().with_context(|| {
            format!(
                "Could not compare page {} against {}",
                page_number(pair.left),
                page_number(pair.right)
            )
        })?;
        items.push(ReportItem {
            pair,
            status,
            previews,
        });
    }
    let mut out = BufWriter::new(file);
    write_report(&mut out, left, right, l.len(), r.len(), &items)?;
    out.into_inner()?
        .persist_noclobber(output)
        .context("Could not save without overwriting an existing report")?;
    Ok(())
}

fn html_text(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '\'' => escaped.push_str("&#39;"),
            '"' => escaped.push_str("&quot;"),
            _ if ch.is_control() => {}
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn page_number(index: Option<usize>) -> String {
    index.map_or("—".into(), |i| (i + 1).to_string())
}

fn base64(mut out: impl Write, bytes: &[u8]) -> Result<()> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    // Encode three input bytes into four ASCII bytes. Buffers at most one
    // preview's encoding in memory, then writes it to the report.
    let mut data = Vec::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let a = chunk[0];
        let b = chunk.get(1).copied();
        let c = chunk.get(2).copied();
        data.push(ALPHABET[usize::from(a >> 2)]);
        data.push(ALPHABET[usize::from(((a & 3) << 4) | (b.unwrap_or_default() >> 4))]);
        data.push(b.map_or(b'=', |v| {
            ALPHABET[usize::from(((v & 15) << 2) | (c.unwrap_or_default() >> 6))]
        }));
        data.push(c.map_or(b'=', |v| ALPHABET[usize::from(v & 63)]));
    }
    out.write_all(&data)?;
    Ok(())
}

const INTRO: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; img-src data:; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>PDF comparison | The Clerk</title>
<style>
:root{color-scheme:light;font:16px/1.5 system-ui,sans-serif;color:#162039;background:#f7f8fc}
*{box-sizing:border-box}
body{margin:0}
main{max-width:76rem;margin:auto;padding:clamp(1rem,4vw,3rem)}
header,.changes,.index{margin:0 0 2rem}
header{border-bottom:1px solid #d7ddea;padding-bottom:1.5rem}
h1,h2,h3,p{margin:0 0 .6rem}
h1{font-size:clamp(2rem,6vw,3.55rem);line-height:1.07;letter-spacing:-.045em}
h2{letter-spacing:-.02em}
.kicker,.number{letter-spacing:.11em;font-weight:750;text-transform:uppercase;font-size:.76rem;color:#384d84}
.files,.counts,.pics{display:grid;gap:.75rem;margin-block:1.15rem}
.files{grid-template-columns:repeat(auto-fit,minmax(min(16rem,100%),1fr))}
.counts{grid-template-columns:repeat(auto-fit,minmax(min(9rem,100%),1fr))}
.files>div,.counts>div,article{background:white;border:1px solid #d7ddea;border-radius:.8rem;padding:.9rem 1rem}
.files strong{display:block;overflow-wrap:anywhere}
small,.method{font-size:.88rem;color:#475670}
.counts dt{font-size:.88rem}
.counts dd{font-size:1.7rem;font-weight:720;margin:0}
.counts .changed,.badge.changed{color:#96033f}
.counts .added,.badge.added{color:#0b5b36}
.counts .removed,.badge.removed{color:#833405}
.method{max-width:66ch}
article{margin-block:.9rem}
article h3{display:flex;gap:.7rem;align-items:center;flex-wrap:wrap}
.badge{font-size:.82rem;border-radius:999px;background:#f1f3f8;padding:.18rem .55rem}
.pics{grid-template-columns:repeat(auto-fit,minmax(min(13rem,100%),1fr));align-items:start}
figure{margin:0;min-width:0}
figcaption{font-size:.82rem;color:#475670;margin-bottom:.3rem}
img{display:block;max-width:100%;height:auto;background:white;border:1px solid #d7ddea}
summary{cursor:pointer;font-weight:650}
table{border-collapse:collapse;margin-top:.7rem;width:100%}
th,td{text-align:left;padding:.43rem .7rem;border-bottom:1px solid #d7ddea}
a{color:#253d91;text-underline-offset:.18em}
@media print{main{max-width:none;padding:0}article{break-inside:avoid}}
</style>
</head>
<body><main>
"#;

fn write_report(
    mut out: impl Write,
    left: &Path,
    right: &Path,
    nl: usize,
    nr: usize,
    items: &[ReportItem],
) -> Result<()> {
    fn filename(path: &Path) -> String {
        html_text(&path.file_name().unwrap_or_default().to_string_lossy())
    }
    out.write_all(INTRO.as_bytes())?;
    writeln!(
        out,
        r#"<header><p class="kicker">The Clerk · Visual review</p>
<h1>PDF comparison</h1><div class="files">
<div><small>Before · {} pages</small><strong><bdi>{}</bdi></strong></div>
<div><small>After · {} pages</small><strong><bdi>{}</bdi></strong></div>
</div>"#,
        nl,
        filename(left),
        nr,
        filename(right)
    )?;
    let mut counts = [0usize; 4];
    for item in items {
        counts[match item.status {
            Status::Same => 0,
            Status::Changed(_) => 1,
            Status::Added => 2,
            Status::Removed => 3,
        }] += 1;
    }
    writeln!(
        out,
        r#"<dl class="counts" aria-label="Comparison summary">
<div><dt>No visible change</dt><dd>{}</dd></div>
<div class="changed"><dt>Changed</dt><dd>{}</dd></div>
<div class="added"><dt>Added</dt><dd>{}</dd></div>
<div class="removed"><dt>Removed</dt><dd>{}</dd></div></dl>
<p class="method"><strong>Visual only.</strong> Pages are rendered locally at {DPI} DPI and compared as JPEG pixels. A pixel counts as changed if an RGB channel differs by more than {CHANGE_THRESHOLD}/255, or if it’s outside one page’s boundary. Small changes can be missed. Links, metadata, accessibility tags, and invisible text are not compared.</p>
<p class="method">Visually identical renders anchor the page order; remaining pages are paired by position. Moved or repeated pages can appear as additions or removals.</p></header>"#,
        counts[0], counts[1], counts[2], counts[3]
    )?;

    writeln!(
        out,
        r#"<section class="changes" aria-labelledby="changes"><h2 id="changes">Page changes</h2>"#
    )?;
    if counts[1..].iter().all(|&n| n == 0) {
        writeln!(
            out,
            "<p>No visible changes were found at these settings.</p>"
        )?;
    } else {
        writeln!(out, "<p><small>Pink marks a changed region or page boundary. A reduced preview can exaggerate the marked area.</small></p>")?;
    }
    for (i, item) in items.iter().enumerate() {
        if matches!(item.status, Status::Same) {
            continue;
        }
        let n = i + 1;
        let Pair { left, right } = item.pair;
        let label = match (left, right) {
            (Some(l), Some(r)) => format!("Page {} → {}", l + 1, r + 1),
            (Some(l), None) => format!("Before page {}", l + 1),
            (None, Some(r)) => format!("After page {}", r + 1),
            (None, None) => unreachable!("paired at least one page"),
        };
        writeln!(
            out,
            r#"<article id="pair-{n}"><h3>{label} <span class="badge {}">{}</span></h3>"#,
            item.status.class(),
            item.status.name()
        )?;
        if let Status::Changed(delta) = &item.status {
            let (aw, ah) = delta.left_size;
            let (bw, bh) = delta.right_size;
            writeln!(
                out,
                "<p><small>{} of the page pixels differ{}.</small></p>",
                html_text(&delta.rate()),
                if delta.left_size == delta.right_size {
                    String::new()
                } else {
                    format!(" · {aw} × {ah} px → {bw} × {bh} px")
                }
            )?;
        }
        if item.previews.iter().any(Option::is_some) {
            writeln!(out, r#"<div class="pics">"#)?;
            for (preview, caption) in
                item.previews
                    .iter()
                    .zip(["Before", "After", "Difference map"])
            {
                if let Some(preview) = preview {
                    write!(
                        out,
                        r#"<figure><figcaption>{caption}</figcaption><img loading="lazy" alt="{caption}: {label}" width="{}" height="{}" src="data:image/jpeg;base64,"#,
                        preview.width, preview.height
                    )?;
                    base64(&mut out, &preview.data)?;
                    writeln!(out, r#""></figure>"#)?;
                }
            }
            writeln!(out, "</div>")?;
        } else {
            writeln!(
                out,
                "<p><small>Preview omitted to keep the report small.</small></p>"
            )?;
        }
        writeln!(out, "</article>")?;
    }
    writeln!(out, "</section>")?;

    writeln!(
        out,
        r#"<section class="index"><details><summary>All page pairings ({})</summary>
<table><thead><tr><th scope="col">Before</th><th scope="col">After</th><th scope="col">Result</th></tr></thead><tbody>"#,
        items.len()
    )?;
    for (i, item) in items.iter().enumerate() {
        let result = item.status.name();
        let before = page_number(item.pair.left);
        let after = page_number(item.pair.right);
        if matches!(item.status, Status::Same) {
            writeln!(
                out,
                "<tr><td>{before}</td><td>{after}</td><td>{result}</td></tr>"
            )?;
        } else {
            writeln!(
                out,
                r##"<tr><td>{before}</td><td>{after}</td><td><a href="#pair-{}">{result}</a></td></tr>"##,
                i + 1
            )?;
        }
    }
    writeln!(
        out,
        "</tbody></table></details></section></main></body></html>"
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::{dictionary, Document, Object, Stream};
    use std::{fs, process::Command};

    fn pairs(left: &[u64], right: &[u64]) -> Vec<(Option<usize>, Option<usize>)> {
        align(left, right)
            .into_iter()
            .map(|p| (p.left, p.right))
            .collect()
    }

    #[test]
    fn aligns_a_middle_insertion_without_shifting_following_pages() {
        assert_eq!(
            pairs(&[1, 2, 3, 4], &[1, 9, 2, 3, 4]),
            [
                (Some(0), Some(0)),
                (None, Some(1)),
                (Some(1), Some(2)),
                (Some(2), Some(3)),
                (Some(3), Some(4))
            ]
        );
    }

    #[test]
    fn handles_edits_deletions_and_identical_repeated_pages() {
        assert_eq!(
            pairs(&[1, 2, 4, 4, 5], &[1, 3, 4, 4]),
            [
                (Some(0), Some(0)),
                (Some(1), Some(1)),
                (Some(2), Some(2)),
                (Some(3), Some(3)),
                (Some(4), None)
            ]
        );
        assert_eq!(pairs(&[1, 2], &[3]), [(Some(0), Some(0)), (Some(1), None)]);
        assert_eq!(pairs(&[], &[3]), [(None, Some(0))]);
    }

    #[test]
    fn computes_strict_threshold_and_page_union() {
        let a = RgbImage::from_pixel(4, 3, Rgb([255, 255, 255]));
        let mut b = RgbImage::from_pixel(3, 4, Rgb([255, 255, 255]));
        b.put_pixel(0, 0, Rgb([239, 255, 255]));
        b.put_pixel(0, 1, Rgb([238, 255, 255]));
        let diff = Delta::analyze(&a, &b);
        assert_eq!(diff.area, 15);
        assert_eq!(diff.changed, 7); // Six missing pixels and one different RGB.
        assert_eq!(diff.rate(), "46.67%");
        assert!(Delta::analyze(&a, &a).same());
    }

    #[test]
    fn difference_preview_retains_sparse_marks() {
        let a = RgbImage::from_pixel(601, 601, Rgb([255, 255, 255]));
        let mut b = a.clone();
        b.put_pixel(600, 600, Rgb([0, 0, 0]));
        let map = diff_map(&a, &b);
        assert_eq!(map.dimensions(), (PREVIEW_SIDE, PREVIEW_SIDE));
        assert_eq!(
            map.get_pixel(PREVIEW_SIDE - 1, PREVIEW_SIDE - 1).0,
            [213, 20, 93]
        );
        assert_eq!(map.pixels().filter(|p| p.0 == [213, 20, 93]).count(), 1);
        assert_eq!(Delta::analyze(&a, &b).rate(), "<0.01%");
    }

    #[test]
    fn encodes_safe_data_urls_with_all_padding_cases() {
        for (text, expected) in [
            (b"".as_slice(), b"".as_slice()),
            (b"a", b"YQ=="),
            (b"ab", b"YWI="),
            (b"abc", b"YWJj"),
            (&[255u8; 3], b"////"),
        ] {
            let mut out = Vec::new();
            base64(&mut out, text).unwrap();
            assert_eq!(out, expected);
        }
    }

    fn fake_pdf(dest: &Path, codes: &[i32]) {
        let mut doc = Document::with_version("1.4");
        let pages = doc.new_object_id();
        let mut kids = Vec::<Object>::new();
        for code in codes {
            let stream = doc.add_object(Stream::new(
                dictionary! {},
                format!("0.2 0.3 0.7 rg {} 10 22 120 re f\n", code * 12).into_bytes(),
            ));
            kids.push(
                doc.add_object(dictionary! {
                    "Type" => "Page", "Parent" => pages, "Contents" => stream,
                })
                .into(),
            );
        }
        doc.objects.insert(
            pages,
            dictionary! {
                "Type" => "Pages", "Kids" => kids, "Count" => codes.len() as i64,
                "MediaBox" => vec![0.into(), 0.into(), 220.into(), 180.into()],
            }
            .into(),
        );
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
        doc.trailer.set("Root", catalog);
        doc.save(dest).unwrap();
    }

    #[test]
    fn real_pdf_report_is_safe_and_never_overwrites() {
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("before & history.pdf");
        let right = tmp.path().join("after.pdf");
        let report = tmp.path().join("report.html");
        // Changed: 1 → 8. Added: 9. Removed: 4. Unchanged: 2, 3.
        fake_pdf(&left, &[1, 2, 3, 4]);
        fake_pdf(&right, &[8, 2, 9, 3]);
        fs::write(&report, "keep").unwrap();
        assert!(compare(&left, &right, &report).is_err());
        assert_eq!(fs::read_to_string(&report).unwrap(), "keep");
        if !["pdfinfo", "pdftoppm"].iter().all(|tool| {
            Command::new(tool)
                .arg("-v")
                .output()
                .is_ok_and(|o| o.status.success())
        }) {
            return; // Poppler-dependent portion.
        }
        let report = tmp.path().join("fresh-report.html");
        compare(&left, &right, &report).unwrap();
        let html = fs::read_to_string(&report).unwrap();
        assert!(html.contains("before &amp; history.pdf"));
        for status in ["changed", "added", "removed"] {
            assert_eq!(
                html.matches(&format!("class=\"badge {status}\"")).count(),
                1,
                "{status}"
            );
        }
        assert_eq!(html.matches("src=\"data:image/jpeg;base64,").count(), 5);
        assert!(html.contains("default-src 'none'; img-src data:"));
        assert!(!html.contains("<script"));
    }

    #[test]
    fn escapes_markup_in_document_labels() {
        assert_eq!(html_text("a<>&'\"\0"), "a&lt;&gt;&amp;&#39;&quot;");
    }
}

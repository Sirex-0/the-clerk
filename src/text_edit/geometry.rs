//! Geometry for explicitly supported, independently positioned PDF text runs.
//! PDF coordinates are transformed here, never inferred from preview pixels.
use super::{
    direct_open, direct_text_safe, page_content, push_hex, resource, scan_text, Encoding,
    FontCache, Lexer, PageContent, TextTarget, Token, TokenKind, MAX_TEXT,
};
use crate::edit;
use anyhow::{bail, ensure, Context, Result};
use lopdf::{Dictionary, Document, Object, ObjectId};
use std::{collections::HashMap, ops::Range, path::Path, rc::Rc};

mod standard;

const MAX_RUNS: usize = 2048;
const MAX_FONTS: usize = 24;
const MAX_COORD: f64 = 1.0e7;

#[derive(Clone, Debug)]
pub struct TextRun {
    pub target: TextTarget,
    /// [left, top, right, bottom], in points from the visible page's top left.
    pub bounds: [f64; 4],
}

#[derive(Clone, Debug)]
pub struct PageRuns {
    pub width: f64,
    pub height: f64,
    pub runs: Vec<TextRun>,
}

#[derive(Clone, Copy)]
struct Axis {
    sx: f64,
    sy: f64,
    x: f64,
    y: f64,
}

impl Axis {
    const IDENTITY: Self = Self {
        sx: 1.0,
        sy: 1.0,
        x: 0.0,
        y: 0.0,
    };

    fn new([sx, bx, by, sy, x, y]: [f64; 6]) -> Option<Self> {
        (bx == 0.0 && by == 0.0 && sx > 0.0 && sy > 0.0).then_some(Self { sx, sy, x, y })
    }

    fn with(self, local: Self) -> Option<Self> {
        let axis = Self {
            sx: self.sx * local.sx,
            sy: self.sy * local.sy,
            x: self.x + self.sx * local.x,
            y: self.y + self.sy * local.y,
        };
        [axis.sx, axis.sy, axis.x, axis.y]
            .into_iter()
            .all(|v| v.is_finite() && v.abs() <= MAX_COORD)
            .then_some(axis)
    }

    fn translate(self, x: f64, y: f64) -> Option<Self> {
        self.with(Self {
            x,
            y,
            ..Self::IDENTITY
        })
    }
}

#[derive(Clone)]
struct Graphics {
    ctm: Option<Axis>,
    font: Vec<u8>,
    size: f64,
    leading: f64,
    char_spacing: f64,
    word_spacing: f64,
    horizontal: f64,
    rise: f64,
    mode: i64,
    clipped: bool,
    opaque: bool,
}

impl Default for Graphics {
    fn default() -> Self {
        Self {
            ctm: Some(Axis::IDENTITY),
            font: Vec::new(),
            size: 0.0,
            leading: 0.0,
            char_spacing: 0.0,
            word_spacing: 0.0,
            horizontal: 1.0,
            rise: 0.0,
            mode: 0,
            clipped: false,
            opaque: true,
        }
    }
}

enum Widths<'a> {
    Standard(&'a [u8]),
    Simple(u16, &'a [Object]),
    Cid(Vec<f64>),
}

struct Metrics<'a> {
    widths: Widths<'a>,
    bottom: f64,
    top: f64,
}

impl Metrics<'_> {
    fn advance(
        &self,
        doc: &Document,
        encoding: &Encoding,
        bytes: &[u8],
        g: &Graphics,
    ) -> Result<f64> {
        ensure!(
            bytes.len().is_multiple_of(encoding.width),
            "Invalid encoded text run"
        );
        let mut width = 0.0;
        for bytes in bytes.chunks_exact(encoding.width) {
            let code = if bytes.len() == 1 {
                bytes[0].into()
            } else {
                u16::from_be_bytes([bytes[0], bytes[1]])
            };
            let glyph_width = match self.widths {
                Widths::Standard(name) => {
                    let ch = encoding
                        .forward
                        .get(&code)
                        .and_then(|s| s.chars().next())
                        .context("No standard font glyph for this character")?;
                    standard::width(name, ch).context("No on-page metrics for this character")?
                }
                Widths::Simple(first, widths) => {
                    let i = code
                        .checked_sub(first)
                        .context("Glyph precedes font width range")?;
                    pdf_number(
                        doc,
                        widths
                            .get(i as usize)
                            .context("Glyph width is not defined")?,
                    )?
                }
                Widths::Cid(ref widths) => widths[code as usize],
            };
            ensure!(
                (0.0..=8000.0).contains(&glyph_width),
                "Invalid PDF glyph width"
            );
            let word = if bytes.len() == 1 && code == 32 {
                g.word_spacing
            } else {
                0.0
            };
            let advance = glyph_width / 1000.0 * g.size + g.char_spacing + word;
            ensure!(
                advance >= 0.0 && advance.is_finite(),
                "Overlapping text positioning is not supported"
            );
            width += advance;
        }
        let width = width * g.horizontal;
        ensure!(
            width.is_finite() && width <= MAX_COORD,
            "Invalid text run width"
        );
        Ok(width)
    }

    fn array_extent(
        &self,
        doc: &Document,
        encoding: &Encoding,
        items: &[Token<'_>],
        g: &Graphics,
    ) -> Result<f64> {
        let mut cursor = 0.0_f64;
        let mut right = 0.0_f64;
        for item in items {
            if let TokenKind::Text(bytes) = &item.kind {
                cursor += self.advance(doc, encoding, bytes, g)?;
                right = right.max(cursor);
            } else {
                let [adjustment] = numbers(std::slice::from_ref(item))?;
                cursor -= adjustment * g.size * g.horizontal / 1000.0;
                ensure!(
                    (0.0..=MAX_COORD).contains(&cursor),
                    "Text kerning exceeds its safe bounds"
                );
            }
        }
        ensure!(right <= MAX_COORD, "Invalid text run width");
        Ok(right)
    }
}

struct Candidate {
    run: TextRun,
    encoding: Rc<Encoding>,
    graphics: Graphics,
    advance: f64,
    range: Range<usize>,
    array: bool,
}

/// Find click targets for one page without rendering it or changing any file.
pub fn page_text_runs(input: &Path, page: u32) -> Result<PageRuns> {
    let (doc, pages, digest) = direct_open(input)?;
    let id = edit::selection(&pages, &[page])?[0];
    let (width, height) = page_size(&doc, id)?;
    let runs = if let Some(content) = page_content(&doc, id)? {
        candidates(&doc, id, &content, page, digest, width, height)?
            .into_iter()
            .map(|c| c.run)
            .collect()
    } else {
        Vec::new()
    };
    Ok(PageRuns {
        width,
        height,
        runs,
    })
}

/// Enforce the same geometry again on the exact snapshot used to save.
pub(super) fn replacement_patch(
    doc: &Document,
    page: ObjectId,
    content: &PageContent,
    target: &TextTarget,
    replacement: &str,
) -> Result<(Range<usize>, Vec<u8>)> {
    let (width, height) = page_size(doc, page)?;
    let candidate = candidates(
        doc,
        page,
        content,
        target.page,
        target.document_sha256,
        width,
        height,
    )?
    .into_iter()
    .find(|c| {
        c.run.target.stream_id == target.stream_id
            && c.run.target.operand_offset == target.operand_offset
            && c.run.target.original == target.original
    })
    .context("This text no longer has an independently editable position")?;
    let resources = resources(doc, page)?;
    let metrics = metrics_for(doc, resources, &candidate.graphics.font)?;
    let replacement = candidate.encoding.encode(replacement)?;
    let advance = metrics.advance(doc, &candidate.encoding, &replacement, &candidate.graphics)?;
    ensure!(
        advance <= candidate.advance + 1.0e-7,
        "Replacement is too wide for this text run"
    );
    let mut bytes = if candidate.array {
        b"[<".to_vec()
    } else {
        vec![b'<']
    };
    push_hex(&mut bytes, &replacement)?;
    bytes.push(b'>');
    if candidate.array {
        bytes.push(b']');
    }
    Ok((candidate.range, bytes))
}

fn page_size(doc: &Document, page: ObjectId) -> Result<(f64, f64)> {
    let media = edit::inherited(doc, page, b"MediaBox")?.context("Missing PDF MediaBox")?;
    let b = rectangle(doc, media)?;
    ensure!(
        b[0] == 0.0 && b[1] == 0.0 && b[2] > 0.0 && b[3] > 0.0,
        "On-page editing needs a standard PDF page origin"
    );
    if let Some(crop) = edit::inherited(doc, page, b"CropBox")? {
        ensure!(
            rectangle(doc, crop)? == b,
            "On-page editing is not available on cropped pages"
        );
    }
    if let Some(rotation) = edit::inherited(doc, page, b"Rotate")? {
        ensure!(
            doc.dereference(rotation)?.1.as_i64()?.rem_euclid(360) == 0,
            "On-page editing is not available on rotated pages"
        );
    }
    let page = doc.get_dictionary(page)?;
    if let Ok(annotations) = page.get(b"Annots") {
        let annotations = doc.dereference(annotations)?.1;
        ensure!(
            matches!(annotations, Object::Null)
                || matches!(annotations, Object::Array(items) if items.is_empty()),
            "On-page editing cannot safely pick text beneath PDF annotations"
        );
    }
    if let Ok(unit) = page.get(b"UserUnit") {
        ensure!(
            pdf_number(doc, unit)? == 1.0,
            "On-page editing needs standard PDF points"
        );
    }
    Ok((b[2], b[3]))
}

fn resources(doc: &Document, page: ObjectId) -> Result<Option<&Dictionary>> {
    edit::inherited(doc, page, b"Resources")?
        .map(|v| doc.dereference(v).and_then(|(_, value)| value.as_dict()))
        .transpose()
        .map_err(Into::into)
}

fn rectangle(doc: &Document, value: &Object) -> Result<[f64; 4]> {
    let [a, b, c, d] = doc.dereference(value)?.1.as_array()?.as_slice() else {
        bail!("Invalid PDF page rectangle");
    };
    Ok([
        pdf_number(doc, a)?,
        pdf_number(doc, b)?,
        pdf_number(doc, c)?,
        pdf_number(doc, d)?,
    ])
}

fn pdf_number(doc: &Document, value: &Object) -> Result<f64> {
    let n = match doc.dereference(value)?.1 {
        Object::Integer(v) => *v as f64,
        Object::Real(v) => f64::from(*v),
        _ => bail!("Expected a PDF number"),
    };
    ensure!(
        n.is_finite() && n.abs() <= MAX_COORD,
        "Invalid PDF coordinate or metric"
    );
    Ok(n)
}

fn metrics_for<'a>(
    doc: &'a Document,
    resources: Option<&'a Dictionary>,
    name: &[u8],
) -> Result<Metrics<'a>> {
    let font = resource(doc, resources, b"Font", name)?.as_dict()?;
    let subtype = font.get_deref(b"Subtype", doc)?.as_name()?;
    if subtype == b"Type1" {
        let name = font.get_deref(b"BaseFont", doc)?.as_name()?;
        return Ok(Metrics {
            widths: Widths::Standard(name),
            bottom: -0.26,
            top: 0.94,
        });
    }
    let (actual, widths) = if subtype == b"Type0" {
        let list = font.get_deref(b"DescendantFonts", doc)?.as_array()?;
        ensure!(list.len() == 1, "Unsupported PDF font descendants");
        let actual = doc.dereference(&list[0])?.1.as_dict()?;
        (actual, Widths::Cid(cid_widths(doc, actual)?))
    } else {
        ensure!(subtype == b"TrueType", "Unsupported PDF font metrics");
        let first = font.get_deref(b"FirstChar", doc)?.as_i64()?;
        let first = u16::try_from(first).context("Invalid first character")?;
        (
            font,
            Widths::Simple(first, font.get_deref(b"Widths", doc)?.as_array()?),
        )
    };
    let descriptor = actual.get_deref(b"FontDescriptor", doc)?.as_dict()?;
    let bottom = pdf_number(doc, descriptor.get(b"Descent")?)? / 1000.0;
    let top = pdf_number(doc, descriptor.get(b"Ascent")?)? / 1000.0;
    ensure!(
        (-2.0..=0.0).contains(&bottom) && top > 0.0 && top <= 3.0,
        "Invalid font bounds"
    );
    Ok(Metrics {
        widths,
        bottom,
        top,
    })
}

fn cid_widths(doc: &Document, font: &Dictionary) -> Result<Vec<f64>> {
    let default = match font.get(b"DW") {
        Ok(n) => pdf_number(doc, n)?,
        Err(_) => 1000.0,
    };
    let mut widths = vec![default; 65_536];
    let Ok(raw) = font.get(b"W") else {
        return Ok(widths);
    };
    let array = doc.dereference(raw)?.1.as_array()?;
    let mut i = 0;
    let mut last_end = 0;
    while i < array.len() {
        let start = u16::try_from(doc.dereference(&array[i])?.1.as_i64()?)? as usize;
        ensure!(start >= last_end, "Overlapping or unordered CID widths");
        let next = array.get(i + 1).context("Incomplete CID widths")?;
        if let Object::Array(items) = doc.dereference(next)?.1 {
            let end = start
                .checked_add(items.len())
                .filter(|&n| n <= widths.len())
                .context("CID width list exceeds range")?;
            for (slot, raw) in widths[start..end].iter_mut().zip(items) {
                *slot = pdf_number(doc, raw)?;
            }
            last_end = end;
            i += 2;
        } else {
            let last = u16::try_from(doc.dereference(next)?.1.as_i64()?)? as usize;
            ensure!(last >= start, "Invalid CID width interval");
            widths[start..=last].fill(pdf_number(
                doc,
                array.get(i + 2).context("Missing CID width")?,
            )?);
            last_end = last + 1;
            i += 3;
        }
    }
    Ok(widths)
}

fn numbers<const N: usize>(tokens: &[Token<'_>]) -> Result<[f64; N]> {
    ensure!(tokens.len() == N, "Invalid PDF geometry operands");
    let mut values = [0.0; N];
    for (value, token) in values.iter_mut().zip(tokens) {
        let TokenKind::Atom(raw) = token.kind else {
            bail!("Expected numeric PDF geometry")
        };
        let n: f64 = std::str::from_utf8(raw)?.parse()?;
        ensure!(
            n.is_finite() && n.abs() <= MAX_COORD,
            "Invalid PDF geometry value"
        );
        *value = n;
    }
    Ok(values)
}

fn intersects([l, t, r, b]: [f64; 4], [ll, tt, rr, bb]: [f64; 4]) -> bool {
    r.min(rr) - l.max(ll) > 0.25 && b.min(bb) - t.max(tt) > 0.25
}

fn painted_rect(ctm: Axis, x: f64, y: f64, w: f64, h: f64, page_height: f64) -> [f64; 4] {
    let (xx, yy) = (ctm.x + ctm.sx * x, ctm.y + ctm.sy * y);
    let (other_x, other_y) = (xx + ctm.sx * w, yy + ctm.sy * h);
    [
        xx.min(other_x),
        page_height - yy.max(other_y),
        xx.max(other_x),
        page_height - yy.min(other_y),
    ]
}

fn candidates(
    doc: &Document,
    id: ObjectId,
    content: &PageContent,
    page: u32,
    digest: [u8; 32],
    width: f64,
    height: f64,
) -> Result<Vec<Candidate>> {
    let resources = resources(doc, id)?;
    let data = &content.data;
    let mut fonts = FontCache::new();
    let segments = scan_text(doc, resources, data, &mut fonts)?;
    let by_start: HashMap<_, _> = segments
        .iter()
        .enumerate()
        .filter_map(|(i, s)| {
            s.direct_operand
                .as_ref()
                .filter(|_| s.anchored_after && s.independent_start)
                .map(|operand| (operand.range.start, (i, s, operand)))
        })
        .collect();
    let mut lexer = Lexer::new(data);
    let mut state = Graphics::default();
    let mut stack = Vec::new();
    let mut metrics = HashMap::<Vec<u8>, Option<Metrics<'_>>>::new();
    let mut args = Vec::new();
    let mut position = None;
    let mut line = None;
    let mut result = Vec::new();
    // Track simple painted rectangles and image bounds. Any unknown
    // subsequent mark invalidates earlier hits rather than editing text
    // that may no longer be visible under that mark.
    let mut path = Some(Vec::new());
    while let Some(token) = lexer.next(0)? {
        let TokenKind::Atom(op) = token.kind else {
            args.push(token);
            continue;
        };
        if token.is_number() || matches!(op, b"true" | b"false" | b"null") {
            args.push(token);
            continue;
        }
        match op {
            b"q" => stack.push(state.clone()),
            b"Q" => state = stack.pop().context("Unbalanced PDF graphics state")?,
            b"cm" => {
                let axis = Axis::new(numbers(&args)?);
                state.ctm = state
                    .ctm
                    .zip(axis)
                    .and_then(|(outer, local)| outer.with(local));
            }
            b"BT" => {
                line = Some(Axis::IDENTITY);
                position = line;
            }
            b"ET" => {
                line = None;
                position = None;
            }
            b"Tf" => {
                ensure!(args.len() == 2, "Invalid font size");
                state.font = args[0].name()?.to_vec();
                [state.size] = numbers(&args[1..])?;
            }
            b"Tm" => {
                line = Axis::new(numbers(&args)?);
                position = line;
            }
            b"Td" | b"TD" => {
                let [x, y] = numbers(&args)?;
                if op == b"TD" {
                    state.leading = -y;
                }
                line = line.and_then(|line| line.translate(x, y));
                position = line;
            }
            b"T*" => {
                line = line.and_then(|line| line.translate(0.0, -state.leading));
                position = line;
            }
            b"TL" => [state.leading] = numbers(&args)?,
            b"Tc" => [state.char_spacing] = numbers(&args)?,
            b"Tw" => [state.word_spacing] = numbers(&args)?,
            b"Ts" => [state.rise] = numbers(&args)?,
            b"Tz" => {
                let [percent] = numbers(&args)?;
                state.horizontal = percent / 100.0;
            }
            b"Tr" => state.mode = args[0].integer()?,
            b"W" | b"W*" => state.clipped = true,
            b"re" => {
                let [x, y, w, h] = numbers(&args)?;
                path = path.zip(state.ctm).and_then(|(mut parts, ctm)| {
                    if parts.len() >= 64 {
                        return None;
                    }
                    parts.push(painted_rect(ctm, x, y, w, h, height));
                    Some(parts)
                });
            }
            b"m" | b"l" | b"c" | b"v" | b"y" | b"h" => path = None,
            b"n" => path = Some(Vec::new()),
            b"f" | b"F" | b"f*" => {
                if let Some(parts) = &path {
                    result.retain(|candidate: &Candidate| {
                        !parts
                            .iter()
                            .any(|&part| intersects(part, candidate.run.bounds))
                    });
                } else {
                    result.clear();
                }
                path = Some(Vec::new());
            }
            b"S" | b"s" | b"B" | b"B*" | b"b" | b"b*" => {
                result.clear();
                path = Some(Vec::new());
            }
            b"sh" => result.clear(),
            b"Do" => {
                if let Some(ctm) = state.ctm {
                    let image = painted_rect(ctm, 0.0, 0.0, 1.0, 1.0, height);
                    result.retain(|candidate: &Candidate| !intersects(image, candidate.run.bounds));
                } else {
                    result.clear();
                }
            }
            b"gs" => {
                let dict = resource(doc, resources, b"ExtGState", args[0].name()?)?.as_dict()?;
                for key in [b"ca".as_slice(), b"CA"] {
                    if let Ok(value) = dict.get(key) {
                        state.opaque &= pdf_number(doc, value)? == 1.0;
                    }
                }
                if let Ok(mask) = dict.get_deref(b"SMask", doc) {
                    state.opaque &= matches!(mask.as_name(), Ok(b"None"));
                }
            }
            b"'" | b"\"" => {
                result.clear();
                line = line.and_then(|line| line.translate(0.0, -state.leading));
                position = None;
                if op == b"\"" {
                    [state.word_spacing, state.char_spacing] = numbers(&args[..2])?;
                }
            }
            b"Tj" | b"TJ" => {
                let before = result.len();
                let operand_token = args.first().map(|first| match &first.kind {
                    TokenKind::Array(items) if items.len() == 1 => &items[0],
                    _ => first,
                });
                let located = operand_token.and_then(|t| by_start.get(&t.range.start).copied());
                if let (Some((index, segment, operand)), Some(position), Some(ctm)) =
                    (located, position, state.ctm)
                {
                    let parts = &segments[index..index + operand.parts];
                    let total_chars: usize = parts
                        .iter()
                        .map(|s| s.text.chars().take(MAX_TEXT + 1).count())
                        .sum();
                    let original = (1..=MAX_TEXT)
                        .contains(&total_chars)
                        .then(|| parts.iter().map(|s| s.text.as_str()).collect::<String>());
                    if !state.clipped
                        && state.opaque
                        && state.mode == 0
                        && state.size > 0.0
                        && state.horizontal > 0.0
                        && state.char_spacing >= 0.0
                        && state.word_spacing >= 0.0
                    {
                        let original =
                            original.filter(|s| !s.trim().is_empty() && direct_text_safe(s));
                        if metrics.len() >= MAX_FONTS {
                            metrics.clear();
                        }
                        let geometry = metrics
                            .entry(state.font.clone())
                            .or_insert_with(|| metrics_for(doc, resources, &state.font).ok());
                        if let (Some((matrix, geometry)), Some(original)) =
                            (ctm.with(position).zip(geometry.as_ref()), original)
                        {
                            let encoding = Rc::clone(&segment.encoding);
                            let advance = if operand.array {
                                let Some(TokenKind::Array(items)) = args.first().map(|t| &t.kind)
                                else {
                                    bail!("Missing validated PDF text array");
                                };
                                geometry.array_extent(doc, &encoding, items, &state)
                            } else {
                                geometry.advance(doc, &encoding, &segment.bytes, &state)
                            };
                            if let Ok(advance) = advance {
                                let left = matrix.x;
                                let right = left + matrix.sx * advance;
                                let top = height
                                    - (matrix.y
                                        + matrix.sy * (state.rise + state.size * geometry.top));
                                let bottom = height
                                    - (matrix.y
                                        + matrix.sy * (state.rise + state.size * geometry.bottom));
                                if left >= 0.0
                                    && right > left
                                    && right <= width
                                    && top >= 0.0
                                    && bottom > top
                                    && bottom <= height
                                {
                                    if let Some((index, range)) =
                                        content.ranges.iter().enumerate().find(|(_, r)| {
                                            operand.range.start >= r.start
                                                && operand.range.end <= r.end
                                        })
                                    {
                                        let stream_id = content.ids[index];
                                        if content.ids.iter().filter(|&&id| id == stream_id).count()
                                            == 1
                                        {
                                            ensure!(
                                                result.len() < MAX_RUNS,
                                                "Too many text runs for on-page editing"
                                            );
                                            result.push(Candidate {
                                                run: TextRun {
                                                    target: TextTarget {
                                                        page,
                                                        stream_id,
                                                        operand_offset: operand.range.start
                                                            - range.start,
                                                        original,
                                                        document_sha256: digest,
                                                    },
                                                    bounds: [left, top, right, bottom],
                                                },
                                                encoding,
                                                graphics: state.clone(),
                                                advance,
                                                range: operand.range.clone(),
                                                array: operand.array,
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                // An independent text line may resume at Tm/Td/T*, not an
                // operand whose position depends on the previous run width.
                position = None;
                if result.len() == before {
                    result.clear();
                }
            }
            _ => {}
        }
        args.clear();
    }
    // Do not pick an arbitrary underlying string in a spatial overlap.
    let mut ambiguous = vec![false; result.len()];
    for i in 0..result.len() {
        for j in i + 1..result.len() {
            if intersects(result[i].run.bounds, result[j].run.bounds) {
                ambiguous[i] = true;
                ambiguous[j] = true;
            }
        }
    }
    Ok(result
        .into_iter()
        .zip(ambiguous)
        .filter_map(|(c, overlap)| (!overlap).then_some(c))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::{dictionary, Stream};

    fn fixture(
        content: &str,
        properties: Dictionary,
    ) -> Result<(tempfile::TempDir, std::path::PathBuf)> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("fixture.pdf");
        let mut doc = Document::with_version("1.7");
        let parent = doc.new_object_id();
        let font = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica", "Encoding" => "StandardEncoding",
        });
        let resources = doc.add_object(dictionary! { "Font" => dictionary! { "F" => font } });
        let stream = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let mut page = dictionary! { "Type" => "Page", "Parent" => parent, "Contents" => stream };
        for (key, value) in properties.iter() {
            page.set(key.clone(), value.clone());
        }
        let page = doc.add_object(page);
        doc.set_object(
            parent,
            dictionary! {
                "Type" => "Pages", "Kids" => vec![Object::Reference(page)], "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 400.into(), 600.into()],
                "Resources" => resources,
            },
        );
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => parent });
        doc.trailer.set("Root", catalog);
        doc.save(&path)?;
        Ok((dir, path))
    }

    #[test]
    fn repeated_runs_are_distinct_with_top_left_pdf_point_geometry() -> Result<()> {
        let (_dir, input) = fixture(
            "q 2 0 0 2 10 20 cm BT /F 10 Tf 1 0 0 1 20 30 Tm (ABC) Tj 0 -12 Td [(ABC)] TJ ET Q",
            dictionary! {},
        )?;
        let runs = page_text_runs(&input, 1)?;
        assert_eq!((runs.width, runs.height), (400.0, 600.0));
        assert_eq!(runs.runs.len(), 2);
        let a = &runs.runs[0];
        let b = &runs.runs[1];
        assert_eq!(a.target.original, "ABC");
        assert_eq!(a.target.original, b.target.original);
        assert_ne!(a.target.operand_offset, b.target.operand_offset);
        assert_eq!(a.bounds[0], 50.0);
        assert!((a.bounds[2] - 91.12).abs() < 1e-6);
        assert!((b.bounds[1] - a.bounds[1] - 24.0).abs() < 1e-6);
        let output = input.with_file_name("changed.pdf");
        super::super::replace_text_at(&input, &output, &b.target, "AC")?;
        let changed = page_text_runs(&output, 1)?;
        assert_eq!(changed.runs[0].target.original, "ABC");
        assert_eq!(changed.runs[1].target.original, "AC");
        assert_eq!(page_text_runs(&input, 1)?.runs[1].target.original, "ABC");
        Ok(())
    }

    #[test]
    fn unsupported_page_boxes_reject_and_unreliable_runs_do_not_expose_hits() -> Result<()> {
        let literal = "BT /F 12 Tf 1 0 0 1 40 100 Tm (Independent) Tj ET";
        for props in [
            dictionary! { "Rotate" => 90 },
            dictionary! { "CropBox" => vec![5.into(), 5.into(), 300.into(), 500.into()] },
            dictionary! { "UserUnit" => 2 },
            dictionary! { "MediaBox" => vec![(-10).into(), 0.into(), 400.into(), 600.into()] },
        ] {
            let (_dir, input) = fixture(literal, props)?;
            assert!(page_text_runs(&input, 1).is_err());
        }
        for unsafe_content in [
            "BT /F 12 Tf 1 0.2 0 1 40 100 Tm (Skewed) Tj ET",
            "BT /F 12 Tf 1 0 0 1 390 100 Tm (Off the page) Tj ET",
            "BT /F 12 Tf 1 0 0 1 40 100 Tm (Dependent) Tj ( text) Tj ET",
            "q 10 10 400 400 re W n BT /F 12 Tf 1 0 0 1 40 100 Tm (Clipped) Tj ET Q",
            "BT /F 12 Tf 1 0 0 1 40 100 Tm (Same) Tj 1 0 0 1 41 100 Tm (Same) Tj ET",
        ] {
            let (_dir, input) = fixture(unsafe_content, dictionary! {})?;
            assert!(
                page_text_runs(&input, 1)?.runs.is_empty(),
                "{unsafe_content}"
            );
        }
        Ok(())
    }

    #[test]
    fn wider_replacements_fail_without_output() -> Result<()> {
        let (_dir, input) = fixture("BT /F 11 Tf 1 0 0 1 30 360 Tm (ii) Tj ET", dictionary! {})?;
        let target = &page_text_runs(&input, 1)?.runs[0].target;
        let output = input.with_file_name("must-not-exist.pdf");
        assert!(super::super::replace_text_at(&input, &output, target, "WW").is_err());
        assert!(!output.exists());
        Ok(())
    }

    #[test]
    fn later_paint_or_annotations_do_not_expose_occluded_text() -> Result<()> {
        let label = "BT /F 12 Tf 1 0 0 1 40 100 Tm (Original) Tj ET";
        let hidden = format!(
            "{label} 1 g 37 86 90 40 re f BT /F 12 Tf 1 0 0 1 40 100 Tm [(New) -250 ( text)] TJ ET"
        );
        let (_dir, input) = fixture(&hidden, dictionary! {})?;
        assert!(page_text_runs(&input, 1)?.runs.is_empty());

        let clear = format!("{label} 1 g 5 10 90 20 re f");
        let (_dir, input) = fixture(&clear, dictionary! {})?;
        assert_eq!(page_text_runs(&input, 1)?.runs.len(), 1);

        let annotations = vec![Object::Dictionary(dictionary! {
            "Type" => "Annot", "Subtype" => "Stamp",
            "Rect" => vec![0.into(), 0.into(), 180.into(), 180.into()]
        })];
        let (_dir, input) = fixture(label, dictionary! { "Annots" => annotations })?;
        assert!(page_text_runs(&input, 1).is_err());
        Ok(())
    }

    #[test]
    fn grouped_kerning_array_rewrites_only_the_clicked_text_and_keeps_neighbor_position(
    ) -> Result<()> {
        let original_content = "BT /F 12 Tf 1 0 0 1 35 500 Tm [(MAR) 15 (INA) -30 ( DRAFT)] TJ 1 0 0 1 260 500 Tm (Keep nearby) Tj ET";
        let (_dir, input) = fixture(original_content, dictionary! {})?;
        let source_bytes = std::fs::read(&input)?;
        let page = page_text_runs(&input, 1)?;
        assert_eq!(page.runs.len(), 2);
        let grouped = &page.runs[0];
        let neighbor = &page.runs[1];
        assert_eq!(grouped.target.original, "MARINA DRAFT");
        assert_eq!(
            original_content.as_bytes()[grouped.target.operand_offset],
            b'['
        );
        assert_eq!(neighbor.target.original, "Keep nearby");
        let wider = input.with_file_name("wider.pdf");
        assert!(
            super::super::replace_text_at(&input, &wider, &grouped.target, "WWWWWWWWWWWW").is_err()
        );
        assert!(!wider.exists());
        let output = input.with_file_name("edited.pdf");
        super::super::replace_text_at(&input, &output, &grouped.target, "MARINA FINAL")?;
        assert_eq!(std::fs::read(&input)?, source_bytes);
        let text = Document::load(&output)?.extract_text(&[1])?;
        assert!(text.contains("MARINA FINAL"), "{text}");
        assert!(!text.contains("DRAFT"), "{text}");
        let after = page_text_runs(&output, 1)?;
        assert_eq!(after.runs[0].target.original, "MARINA FINAL");
        assert_eq!(after.runs[1].target.original, "Keep nearby");
        assert_eq!(after.runs[1].bounds, neighbor.bounds);
        Ok(())
    }

    #[test]
    fn grouped_targets_do_not_cross_large_gaps_or_reposition_dependent_text() -> Result<()> {
        for contents in [
            "BT /F 12 Tf 1 0 0 1 35 500 Tm [(LEFT) -700 (RIGHT)] TJ ET",
            "BT /F 12 Tf 1 0 0 1 35 500 Tm [(LEFT) 0 (RIGHT)] TJ (tail) Tj ET",
            "BT /F 12 Tf 1 0 0 1 35 500 Tm (start) Tj [(LEFT) 0 (RIGHT)] TJ ET",
        ] {
            let (_dir, input) = fixture(contents, dictionary! {})?;
            assert!(page_text_runs(&input, 1)?.runs.is_empty(), "{contents}");
        }
        Ok(())
    }
}

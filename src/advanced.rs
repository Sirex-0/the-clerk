//! Page crop boxes and visible text overlays. Neither operation permanently
//! hides underlying text or graphics; use a redaction tool for that.

use std::path::Path;

use anyhow::{bail, ensure, Context, Result};
use lopdf::{
    content::{Content, Operation},
    dictionary, Dictionary, Document, Object, ObjectId, Stream, StringFormat,
};

use crate::edit::{inherited, open, save, selection};

/// Inset the currently visible page rectangle by [top, right, bottom, left]
/// PDF points as seen by a reader (including the page's existing rotation).
/// The original page content and media box are retained.
pub fn crop(input: &Path, output: &Path, margins: [f64; 4], pages: &[u32]) -> Result<()> {
    ensure!(
        margins
            .iter()
            .all(|value| value.is_finite() && *value >= 0.0),
        "Crop margins must be finite, non-negative numbers"
    );
    modify_pages(input, output, pages, |doc, id, view, _| {
        let [top, right, bottom, left] = margins.map(|pts| pts / view.unit);
        let (w, h) = view.size();
        ensure!(
            left + right < w && bottom + top < h,
            "Crop margins leave no visible page"
        );
        let (x0, y0) = view.to_user(left, bottom);
        let (x1, y1) = view.to_user(w - right, h - top);
        let bounds = Rect::normalized(x0, y0, x1, y1);
        // PDF real numbers are serialized as f32 by lopdf.
        ensure!(
            (bounds.x0 as f32) < (bounds.x1 as f32) && (bounds.y0 as f32) < (bounds.y1 as f32),
            "Crop rectangle is too small at PDF coordinate precision"
        );
        doc.get_dictionary_mut(id)?
            .set("CropBox", bounds.values().map(Object::from).to_vec());
        Ok(())
    })
}

/// Add a bottom-centered page number in visual coordinates. Numbers are
/// consecutive within the selection, in its specified order.
pub fn page_numbers(input: &Path, output: &Path, start: u32, pages: &[u32]) -> Result<()> {
    ensure!(start > 0, "Page numbering must start at 1 or higher");
    place_text(input, output, pages, Overlay::Number(start))
}

/// Add a centered, diagonal text watermark without rasterizing the page.
/// Text must be printable Windows-1252 (maximum 120 characters).
pub fn watermark(input: &Path, output: &Path, text: &str, pages: &[u32]) -> Result<()> {
    place_text(input, output, pages, Overlay::Watermark(label(text, 120)?))
}

/// Add a visible typed signature at the lower right of selected pages.
/// This is a text imprint, not a certificate-based digital signature.
pub fn stamp_signature(input: &Path, output: &Path, text: &str, pages: &[u32]) -> Result<()> {
    place_text(input, output, pages, Overlay::Signature(label(text, 64)?))
}

fn modify_pages(
    input: &Path,
    output: &Path,
    pages: &[u32],
    mut edit: impl FnMut(&mut Document, ObjectId, View, usize) -> Result<()>,
) -> Result<()> {
    let (mut doc, all) = open(input)?;
    ensure!(
        doc.max_id <= 8_388_607,
        "PDF object number exceeds the supported range"
    );
    let selected = selection(&all, pages)?;
    for (index, id) in selected.into_iter().enumerate() {
        let mut change = || {
            let view = View::new(&doc, id)?;
            edit(&mut doc, id, view, index)
        };
        change().with_context(|| {
            format!(
                "Cannot edit page {}",
                pages.get(index).copied().map_or(index + 1, |n| n as usize)
            )
        })?;
    }
    save(doc, output, all.len())
}

#[derive(Clone, Copy)]
struct Rect {
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
}

impl Rect {
    fn normalized(a: f64, b: f64, c: f64, d: f64) -> Self {
        Self {
            x0: a.min(c),
            y0: b.min(d),
            x1: a.max(c),
            y1: b.max(d),
        }
    }

    fn parse(doc: &Document, object: &Object) -> Result<Self> {
        let array = doc.dereference(object)?.1.as_array()?;
        let [a, b, c, d] = array.as_slice() else {
            bail!("PDF page rectangle requires four coordinates");
        };
        Ok(Self::normalized(
            number(doc, a)?,
            number(doc, b)?,
            number(doc, c)?,
            number(doc, d)?,
        ))
    }

    fn intersect(self, rhs: Self) -> Self {
        Self {
            x0: self.x0.max(rhs.x0),
            y0: self.y0.max(rhs.y0),
            x1: self.x1.min(rhs.x1),
            y1: self.y1.min(rhs.y1),
        }
    }

    fn values(self) -> [f64; 4] {
        [self.x0, self.y0, self.x1, self.y1]
    }
}

fn number(doc: &Document, value: &Object) -> Result<f64> {
    let num = match doc.dereference(value)?.1 {
        Object::Integer(n) => *n as f64,
        Object::Real(n) => f64::from(*n),
        _ => bail!("Invalid PDF coordinate"),
    };
    ensure!(
        num.is_finite() && num.abs() <= 1.0e12,
        "PDF coordinate exceeds supported range"
    );
    Ok(num)
}

#[derive(Clone, Copy)]
struct View {
    bounds: Rect,
    turns: i64,
    unit: f64,
}

impl View {
    fn new(doc: &Document, id: ObjectId) -> Result<Self> {
        let raw_media = inherited(doc, id, b"MediaBox")?.context("Page has no media box")?;
        let media = Rect::parse(doc, raw_media)?;
        let bounds = match inherited(doc, id, b"CropBox")? {
            Some(r) => media.intersect(Rect::parse(doc, r)?),
            None => media,
        };
        ensure!(
            bounds.x1 > bounds.x0 && bounds.y1 > bounds.y0,
            "Page has no visible area"
        );
        let rotate = match inherited(doc, id, b"Rotate")? {
            Some(r) => doc.dereference(r)?.1.as_i64()?,
            None => 0,
        };
        ensure!(rotate % 90 == 0, "Page has an invalid rotation");
        let page = doc.get_dictionary(id)?;
        let unit = match page.get(b"UserUnit") {
            Ok(v) if !matches!(v, Object::Null) => number(doc, v)?,
            _ => 1.0,
        };
        ensure!(
            unit > 0.0 && unit <= 75_000.0,
            "Page has an unsupported UserUnit"
        );
        Ok(Self {
            bounds,
            turns: rotate.rem_euclid(360) / 90,
            unit,
        })
    }

    fn size(self) -> (f64, f64) {
        let (w, h) = (
            self.bounds.x1 - self.bounds.x0,
            self.bounds.y1 - self.bounds.y0,
        );
        if self.turns % 2 == 0 {
            (w, h)
        } else {
            (h, w)
        }
    }

    /// PDF matrix transforming visual (bottom-left origin) into page space.
    fn matrix(self) -> [f64; 6] {
        let Rect { x0, y0, x1, y1 } = self.bounds;
        match self.turns {
            1 => [0.0, 1.0, -1.0, 0.0, x1, y0],
            2 => [-1.0, 0.0, 0.0, -1.0, x1, y1],
            3 => [0.0, -1.0, 1.0, 0.0, x0, y1],
            _ => [1.0, 0.0, 0.0, 1.0, x0, y0],
        }
    }

    fn to_user(self, x: f64, y: f64) -> (f64, f64) {
        let [a, b, c, d, e, f] = self.matrix();
        (a * x + c * y + e, b * x + d * y + f)
    }
}

enum Overlay {
    Number(u32),
    Watermark(Vec<u8>),
    Signature(Vec<u8>),
}

#[derive(Clone, Copy)]
struct OverlayObjects {
    prefix: ObjectId,
    font: ObjectId,
    transparency: Option<ObjectId>,
}

fn place_text(input: &Path, output: &Path, pages: &[u32], overlay: Overlay) -> Result<()> {
    let mut objects = None;
    modify_pages(input, output, pages, |doc, id, view, index| {
        // Share the added font and graphics-state objects across selected
        // pages. Existing page streams and resources keep their original IDs.
        let objects = *objects.get_or_insert_with(|| {
            let prefix = doc.add_object(Stream::new(dictionary! {}, b"q\n".to_vec()));
            let face = if matches!(overlay, Overlay::Signature(_)) {
                "Courier-BoldOblique"
            } else {
                "Courier-Bold"
            };
            let font = doc.add_object(dictionary! {
                "Type" => "Font", "Subtype" => "Type1",
                "BaseFont" => face, "Encoding" => "WinAnsiEncoding"
            });
            if doc.version.as_str() < "1.4" {
                doc.version = "1.4".to_string();
            }
            let transparency = if matches!(overlay, Overlay::Watermark(_)) {
                Some(doc.add_object(dictionary! {
                    "Type" => "ExtGState", "ca" => 0.28, "CA" => 0.28, "BM" => "Normal"
                }))
            } else {
                None
            };
            OverlayObjects {
                prefix,
                font,
                transparency,
            }
        });
        let mut resources = match inherited(doc, id, b"Resources")? {
            Some(v) => doc.dereference(v)?.1.as_dict()?.clone(),
            None => Dictionary::new(),
        };
        let font_name = add_resource(doc, &mut resources, "Font", "ClerkLabel", objects.font)?;
        let gs = objects
            .transparency
            .map(|id| add_resource(doc, &mut resources, "ExtGState", "ClerkOpacity", id))
            .transpose()?;
        let stream = overlay_stream(view, &overlay, index, font_name, gs)?;
        let mut contents = page_contents(doc, id)?;
        contents.insert(0, Object::Reference(objects.prefix));
        contents.push(Object::Reference(doc.add_object(stream)));
        let page = doc.get_dictionary_mut(id)?;
        page.set("Resources", resources);
        page.set("Contents", contents);
        Ok(())
    })
}

fn add_resource(
    doc: &Document,
    resources: &mut Dictionary,
    group: &str,
    prefix: &str,
    id: ObjectId,
) -> Result<Vec<u8>> {
    let mut dict = match resources.get(group.as_bytes()) {
        Ok(v) if !matches!(v, Object::Null) => doc.dereference(v)?.1.as_dict()?.clone(),
        _ => Dictionary::new(),
    };
    let mut name = prefix.as_bytes().to_vec();
    for i in 1..=dict.len() {
        if !dict.has(&name) {
            break;
        }
        name = format!("{prefix}{i}").into_bytes();
    }
    dict.set(name.clone(), id);
    resources.set(group, dict);
    Ok(name)
}

fn page_contents(doc: &Document, page: ObjectId) -> Result<Vec<Object>> {
    let page = doc.get_dictionary(page)?;
    let Ok(value) = page.get(b"Contents") else {
        return Ok(Vec::new());
    };
    let (id, value) = doc.dereference(value)?;
    match value {
        Object::Null => Ok(Vec::new()),
        Object::Stream(_) => Ok(vec![Object::Reference(
            id.context("Page content stream must be indirect")?,
        )]),
        Object::Array(values) => values
            .iter()
            .map(|v| {
                let (id, stream) = doc.dereference(v)?;
                stream.as_stream()?;
                Ok(Object::Reference(
                    id.context("Page content stream must be indirect")?,
                ))
            })
            .collect(),
        _ => bail!("Invalid PDF page content streams"),
    }
}

fn overlay_stream(
    view: View,
    overlay: &Overlay,
    index: usize,
    font: Vec<u8>,
    gs: Option<Vec<u8>>,
) -> Result<Stream> {
    let (w, h) = view.size();
    let (label, font_size, matrix, mut ops) = match overlay {
        Overlay::Number(start) => {
            let number = u32::try_from(index)
                .ok()
                .and_then(|offset| start.checked_add(offset))
                .context("Page number is too large")?;
            let text = number.to_string().into_bytes();
            let (size, matrix, ops) = footer(view, text.len(), false);
            (text, size, matrix, ops)
        }
        Overlay::Signature(bytes) => {
            let (size, matrix, ops) = footer(view, bytes.len(), true);
            (bytes.clone(), size, matrix, ops)
        }
        Overlay::Watermark(bytes) => {
            let (sin, cos) = (std::f64::consts::PI / 6.0).sin_cos();
            let width_em = bytes.len() as f64 * 0.6;
            let bbox_em = width_em + 0.3;
            let size = (44.0 / view.unit)
                .min(w * 0.85 / (bbox_em * cos + sin))
                .min(h * 0.85 / (bbox_em * sin + cos));
            // Offset the baseline by half the text advance and center the
            // visual glyph height above that baseline.
            let advance = width_em * size * 0.5;
            let lift = size * 0.25;
            let x = w * 0.5 - cos * advance + sin * lift;
            let y = h * 0.5 - sin * advance - cos * lift;
            let ops = vec![
                Operation::new(
                    "gs",
                    vec![Object::Name(
                        gs.context("Missing watermark opacity resource")?,
                    )],
                ),
                // Use both light fill and a dark outline for contrast over
                // light and dark backgrounds without opaque page coverage.
                real("g", [1.0]),
                real("G", [0.08]),
                real("w", [size * 0.028]),
            ];
            (bytes.clone(), size, [cos, sin, -sin, cos, x, y], ops)
        }
    };
    ensure!(
        font_size.is_finite() && font_size as f32 > 0.0,
        "Page is too small to add text"
    );
    let mut operations = vec![
        op("n"),
        op("Q"),
        op("q"),
        real("cm", view.matrix()),
        Operation::new("BMC", vec![Object::Name(b"Artifact".to_vec())]),
    ];
    operations.append(&mut ops);
    operations.push(op("BT"));
    if matches!(overlay, Overlay::Watermark(_)) {
        operations.push(Operation::new("Tr", vec![2.into()]));
    }
    operations.extend([
        Operation::new("Tf", vec![Object::Name(font), Object::from(font_size)]),
        real("Tm", matrix),
        Operation::new("Tj", vec![Object::String(label, StringFormat::Hexadecimal)]),
        op("ET"),
        op("EMC"),
        op("Q"),
    ]);
    // A boundary newline prevents the suffix being swallowed by a comment
    // at the end of an otherwise well-formed original content stream.
    let mut content = b"\n".to_vec();
    content.extend(Content { operations }.encode()?);
    content.push(b'\n');
    Ok(Stream::new(dictionary! {}, content))
}

fn footer(view: View, len: usize, signature: bool) -> (f64, [f64; 6], Vec<Operation>) {
    let (w, h) = view.size();
    let width_em = len as f64 * 0.6;
    let (max_size, width_fraction) = if signature {
        (16.0, 0.42)
    } else {
        (11.0, 0.80)
    };
    let size = (max_size / view.unit)
        .min(w * width_fraction / (width_em + 0.7))
        .min(h * 0.24);
    let padding = size * 0.35;
    let width = width_em * size;
    let bottom = (9.0 / view.unit).min(h * 0.08);
    let x = if signature {
        let side = (12.0 / view.unit).min(w * 0.05);
        w - side - width - padding
    } else {
        (w - width) * 0.5
    };
    let y = bottom + size * 0.35;
    // White backing keeps the text legible over dark artwork.
    let ops = vec![
        real("g", [1.0]),
        real(
            "re",
            [x - padding, bottom, width + 2.0 * padding, size * 1.18],
        ),
        op("f"),
        real("g", [0.12]),
    ];
    (size, [1.0, 0.0, 0.0, 1.0, x, y], ops)
}

fn op(operator: &str) -> Operation {
    Operation::new(operator, Vec::new())
}

fn real<const N: usize>(operator: &str, values: [f64; N]) -> Operation {
    Operation::new(operator, values.into_iter().map(Object::from).collect())
}

fn label(text: &str, max: usize) -> Result<Vec<u8>> {
    ensure!(
        !text.chars().any(char::is_control),
        "Text cannot contain tabs, newlines or other control characters"
    );
    let text = text.trim();
    ensure!(
        (1..=max).contains(&text.chars().count()),
        "Enter 1–{max} characters"
    );
    // These are the characters in Windows-1252 at bytes 0x80–0x9F.
    const CP1252: [char; 32] = [
        '€', '\0', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\0', 'Ž', '\0', '\0',
        '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\0', 'ž', 'Ÿ',
    ];
    text.chars()
        .map(|c| match c {
            ' '..='~' | '\u{a0}'..='\u{ff}' => Ok(c as u8),
            c if !c.is_control() => CP1252
                .iter()
                .position(|&x| x == c)
                .map(|i| i as u8 + 0x80)
                .with_context(|| {
                    format!("Unsupported character {c:?}; use printable Windows-1252 text")
                }),
            _ => bail!("Text cannot contain tabs, newlines or other control characters"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn fixture(path: &Path) -> Result<(ObjectId, ObjectId)> {
        let mut doc = Document::with_version("1.7");
        let parent = doc.new_object_id();
        let original_font = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica"
        });
        let fonts = doc.add_object(dictionary! {
            "ClerkLabel" => original_font
        });
        let resources = doc.add_object(dictionary! { "Font" => fonts });
        let contents = doc.add_object(Stream::new(
            dictionary! {},
            b"BT /ClerkLabel 12 Tf 35 80 Td (Original text) Tj ET 1 0 0 1 200 150 cm % end"
                .to_vec(),
        ));
        let content_array = doc.add_object(vec![Object::Reference(contents)]);
        let first = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => parent, "Contents" => content_array, "UserUnit" => 2,
        });
        let second = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => parent, "Contents" => content_array, "Rotate" => 270,
        });
        doc.set_object(parent, dictionary! {
            "Type" => "Pages", "Kids" => vec![Object::Reference(first), Object::Reference(second)],
            "Count" => 2, "Rotate" => 90, "Resources" => resources,
            "MediaBox" => vec![(-20).into(), 20.into(), 280.into(), 420.into()],
            "CropBox" => vec![30.into(), 50.into(), 230.into(), 350.into()],
        });
        let root = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => parent, "Lang" => Object::string_literal("en") });
        doc.trailer.set("Root", root);
        doc.save(path)?;
        Ok((contents, resources))
    }

    #[test]
    fn crop_maps_visual_margins_to_inherited_box_without_touching_contents() -> Result<()> {
        let dir = tempdir()?;
        let input = dir.path().join("input.pdf");
        let output = dir.path().join("out.pdf");
        let (stream, _) = fixture(&input)?;
        let before = fs::read(&input)?;
        crop(&input, &output, [20.0, 40.0, 60.0, 80.0], &[1])?;
        let (doc, pages) = open(&output)?;
        let first = doc.get_dictionary(pages[0])?;
        let crop = Rect::parse(&doc, first.get(b"CropBox")?)?;
        assert_eq!(crop.values(), [40.0, 90.0, 200.0, 330.0]);
        assert!(!first.has(b"MediaBox"));
        assert!(!doc.get_dictionary(pages[1])?.has(b"CropBox"));
        assert!(doc.objects.contains_key(&stream));
        assert_eq!(fs::read(input)?, before);
        Ok(())
    }

    #[test]
    fn view_matrix_uses_visual_origin_for_all_rotations() {
        let bounds = Rect::normalized(10.0, 20.0, 210.0, 320.0);
        let origins = [(10.0, 20.0), (210.0, 20.0), (210.0, 320.0), (10.0, 320.0)];
        for (turns, origin) in origins.into_iter().enumerate() {
            let view = View {
                bounds,
                turns: turns as i64,
                unit: 1.0,
            };
            let (w, h) = view.size();
            assert_eq!(view.to_user(0.0, 0.0), origin);
            let opposite = view.to_user(w, h);
            assert_eq!(
                Rect::normalized(origin.0, origin.1, opposite.0, opposite.1).values(),
                bounds.values()
            );
        }
    }

    fn overlay_ops(doc: &Document, page: ObjectId) -> Result<Content<Vec<Operation>>> {
        let refs = page_contents(doc, page)?;
        let overlay = doc
            .get_object(refs.last().context("Missing overlay")?.as_reference()?)?
            .as_stream()?;
        Ok(Content::decode(&overlay.content)?)
    }

    #[test]
    fn numbers_in_selection_order_and_keeps_original_streams_and_shared_resources() -> Result<()> {
        let dir = tempdir()?;
        let input = dir.path().join("input.pdf");
        let output = dir.path().join("out.pdf");
        let (contents, resources) = fixture(&input)?;
        page_numbers(&input, &output, 9, &[2, 1])?;
        let (doc, pages) = open(&output)?;
        let source = Document::load(&input)?;
        assert_eq!(
            doc.get_object(contents)?.as_stream()?.content,
            source.get_object(contents)?.as_stream()?.content,
        );
        assert_eq!(doc.get_object(resources)?, source.get_object(resources)?);
        assert!(doc.catalog()?.has(b"Lang"));
        for (page, expected) in pages.into_iter().zip([b"10".as_slice(), b"9".as_slice()]) {
            let content = overlay_ops(&doc, page)?;
            let by_op = |name| {
                content
                    .operations
                    .iter()
                    .find(|op| op.operator == name)
                    .unwrap()
            };
            assert_eq!(by_op("Tj").operands[0].as_str()?, expected);
            assert_eq!(by_op("Tf").operands[0].as_name()?, b"ClerkLabel1");
            assert_eq!(by_op("cm").operands.len(), 6);
            let contents = doc.get_page_content(page)?;
            assert!(contents.starts_with(b"q\n"));
            assert!(contents
                .windows(b"% end\nn\nQ\nq\n".len())
                .any(|bytes| bytes == b"% end\nn\nQ\nq\n"));
        }
        Ok(())
    }

    #[test]
    fn watermark_clones_resources_on_selected_page_and_encodes_text() -> Result<()> {
        let dir = tempdir()?;
        let input = dir.path().join("input.pdf");
        let output = dir.path().join("out.pdf");
        fixture(&input)?;
        watermark(&input, &output, " Réunion – €5 (draft) ", &[2])?;
        let (doc, pages) = open(&output)?;
        assert!(!doc.get_dictionary(pages[0])?.has(b"Resources"));
        let page = doc.get_dictionary(pages[1])?;
        let opacity = page
            .get(b"Resources")?
            .as_dict()?
            .get(b"ExtGState")?
            .as_dict()?;
        assert_eq!(
            opacity
                .get_deref(b"ClerkOpacity", &doc)?
                .as_dict()?
                .get(b"ca")?
                .as_f32()?,
            0.28
        );
        let text = overlay_ops(&doc, pages[1])?
            .operations
            .into_iter()
            .find(|op| op.operator == "Tj")
            .unwrap();
        assert_eq!(text.operands[0].as_str()?, b"R\xe9union \x96 \x805 (draft)");
        Ok(())
    }

    #[test]
    fn typed_signature_is_visible_text_not_a_pdf_signature_field() -> Result<()> {
        let dir = tempdir()?;
        let input = dir.path().join("input.pdf");
        let output = dir.path().join("out.pdf");
        fixture(&input)?;
        assert!(stamp_signature(&input, &output, &"X".repeat(65), &[1]).is_err());
        stamp_signature(&input, &output, "A. Sample", &[2])?;
        let (doc, pages) = open(&output)?;
        assert!(!doc.catalog()?.has(b"AcroForm"));
        assert!(!doc.get_dictionary(pages[0])?.has(b"Resources"));
        let font = doc.get_page_fonts(pages[1])?;
        assert_eq!(
            font[b"ClerkLabel1".as_slice()]
                .get(b"BaseFont")?
                .as_name()?,
            b"Courier-BoldOblique"
        );
        let text = overlay_ops(&doc, pages[1])?
            .operations
            .into_iter()
            .find(|op| op.operator == "Tj")
            .unwrap();
        assert_eq!(text.operands[0].as_str()?, b"A. Sample");
        Ok(())
    }

    #[test]
    fn rejects_invalid_values_or_selection_and_never_clobbers() -> Result<()> {
        let dir = tempdir()?;
        let input = dir.path().join("input.pdf");
        let output = dir.path().join("out.pdf");
        fixture(&input)?;
        for margins in [[f64::NAN; 4], [-1.0; 4], [9000.0; 4]] {
            assert!(crop(&input, &output, margins, &[]).is_err());
        }
        for text in ["", "中文", "a\nb", "\nxyz", &"z".repeat(121)] {
            assert!(watermark(&input, &output, text, &[]).is_err());
        }
        assert!(page_numbers(&input, &output, 0, &[]).is_err());
        assert!(page_numbers(&input, &output, u32::MAX, &[]).is_err());
        assert!(page_numbers(&input, &output, 1, &[2, 2]).is_err());
        assert!(page_numbers(&input, &output, 1, &[3]).is_err());
        assert!(!output.exists());
        fs::write(&output, b"keep me")?;
        assert!(watermark(&input, &output, "DRAFT", &[]).is_err());
        assert_eq!(fs::read(output)?, b"keep me");
        Ok(())
    }
}

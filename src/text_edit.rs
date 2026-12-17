//! Edit searchable text, never a visual overlay. Restricted to direct page text in
//! supported Latin Type 1 fonts; this is not a reflow engine or a redaction tool.

use anyhow::{bail, ensure, Context, Result};
use flate2::{Decompress, FlushDecompress, Status};
use lopdf::{Dictionary, Document, Object, ObjectId, Stream};
use std::{ops::Range, path::Path};

use crate::{edit, optimize::live_objects};

const MAX_PAGE_CONTENT: usize = 16 * 1024 * 1024;
const MAX_TOKENS: usize = 524_288;
const MAX_TEXT: usize = 256;
const MAX_OBJECT_NUMBER: u32 = 8_388_607;

struct PageEdit {
    contents: Object,
    new_streams: Vec<(ObjectId, Stream)>,
    count: usize,
}

/// Replace case-sensitive, literal printable ASCII in selected one-based pages.
/// An empty page list selects all pages. Empty replacement text is allowed.
/// The replacement may move text within the same string; it cannot reflow a page.
pub fn replace_text(
    input: &Path,
    output: &Path,
    from: &str,
    to: &str,
    pages: &[u32],
) -> Result<usize> {
    ensure!(!from.is_empty(), "Enter text to find");
    ensure!(
        [from, to]
            .into_iter()
            .all(|s| s.len() <= MAX_TEXT && s.bytes().all(|c| (b' '..=b'~').contains(&c))),
        "Find and replacement text must each be at most {MAX_TEXT} printable ASCII characters"
    );
    ensure!(from != to, "Find and replacement text are identical");
    ensure!(
        !output.try_exists()?,
        "Output already exists: {}",
        output.display()
    );

    let (mut doc, all) = edit::open(input)?;
    let selected = edit::selection(&all, pages)?;
    let catalog = doc.catalog()?;
    ensure!(
        !catalog.has(b"AcroForm")
            && !catalog.has(b"OCProperties")
            && !catalog.has(b"StructTreeRoot"),
        "Text replacement does not support interactive forms, layered, or tagged PDFs"
    );
    let mut count = 0_usize;
    for (index, id) in selected.into_iter().enumerate() {
        let number = pages
            .get(index)
            .map_or(index + 1, |&number| number as usize);
        let plan =
            edit_page(&doc, id, from, to).with_context(|| format!("Cannot edit page {number}"))?;
        if let Some(plan) = plan {
            for (id, stream) in plan.new_streams {
                doc.set_object(id, stream);
                doc.max_id = id.0;
            }
            doc.get_dictionary_mut(id)?.set("Contents", plan.contents);
            count = count
                .checked_add(plan.count)
                .context("Too many replacements")?;
        }
    }
    ensure!(
        count > 0,
        "No editable match. Scanned or outlined text isn't searchable; matches must appear inside a single supported PDF text string"
    );

    // Pages can share a content stream. Use a separate stream for each edited
    // occurrence, then drop originals unless another live object still uses them.
    let live = live_objects(&doc)?;
    doc.objects.retain(|id, _| live.contains(id));
    edit::save(doc, output, all.len())?;
    Ok(count)
}

fn edit_page(doc: &Document, page: ObjectId, from: &str, to: &str) -> Result<Option<PageEdit>> {
    let page_dict = doc.get_dictionary(page)?;
    let Ok(contents) = page_dict.get(b"Contents") else {
        return Ok(None);
    };
    let (first_id, contents) = doc.dereference(contents)?;
    let mut ids = Vec::new();
    let was_array = match contents {
        Object::Null => return Ok(None),
        Object::Stream(_) => {
            ids.push(first_id.context("Direct page content streams are not supported")?);
            false
        }
        Object::Array(items) => {
            for item in items {
                let (id, object) = doc.dereference(item)?;
                object.as_stream()?;
                ids.push(id.context("Direct page content streams are not supported")?);
            }
            true
        }
        _ => bail!("Unsupported page contents"),
    };

    // PDF array contents are interpreted in order as one stream. Keeping the
    // physical boundaries lets us clone only the exact streams we modify.
    let mut data = Vec::new();
    let mut ranges = Vec::with_capacity(ids.len());
    for &id in &ids {
        let start = data.len();
        let stream = doc.get_object(id)?.as_stream()?;
        append_plain(doc, stream, &mut data)?;
        ranges.push(start..data.len());
    }

    let resources = edit::inherited(doc, page, b"Resources")?
        .map(|v| doc.dereference(v).and_then(|(_, v)| v.as_dict()))
        .transpose()?;
    let segments = scan_text(doc, resources, &data)?;
    let pattern = Pattern::new(from.as_bytes());
    let may_have_implicit_space = from.trim().contains(' ');
    ensure!(
        !pattern.spans_segments(&segments, false)
            && !(may_have_implicit_space && pattern.spans_segments(&segments, true)),
        "The search text spans separate PDF text strings. Replace smaller pieces individually"
    );

    let mut patches = Vec::new();
    let mut count = 0_usize;
    let mut upper_bound = data.len();
    for segment in segments {
        let normalized = segment.searchable()?;
        let mut matches = normalized
            .match_indices(from)
            .map(|(start, _)| start)
            .peekable();
        if matches.peek().is_none() {
            continue;
        }
        ensure!(
            to.bytes().all(|c| segment.encoding.maps_ascii(c)),
            "This font can't encode the replacement's apostrophe or backtick as ASCII"
        );

        let start = segment.range.start;
        let end = segment.range.end;
        let mut replacement = vec![b'<'];
        let mut copied = 0;
        for found in matches {
            push_hex(&mut replacement, &segment.bytes[copied..found])?;
            push_hex(&mut replacement, to.as_bytes())?;
            copied = found + from.len();
            count += 1;
        }
        push_hex(&mut replacement, &segment.bytes[copied..])?;
        replacement.push(b'>');
        upper_bound = upper_bound - (end - start) + replacement.len();
        ensure!(
            upper_bound <= MAX_PAGE_CONTENT,
            "Edited page content is too large"
        );
        patches.push((segment.range, replacement));
    }

    if patches.is_empty() {
        return Ok(None);
    }

    let mut new_streams = Vec::new();
    let mut remaining = patches.into_iter().peekable();
    let mut max_id = doc.max_id;
    for (id, scope) in ids.iter_mut().zip(ranges) {
        if !remaining.peek().is_some_and(|(r, _)| r.start < scope.end) {
            continue;
        }
        let mut changed = Vec::new();
        let mut cursor = scope.start;
        while remaining.peek().is_some_and(|(r, _)| r.start < scope.end) {
            let (edit, patch) = remaining.next().unwrap();
            ensure!(
                edit.start >= cursor && edit.end <= scope.end,
                "A PDF text string crosses a physical content stream boundary"
            );
            changed.extend_from_slice(&data[cursor..edit.start]);
            changed.extend_from_slice(&patch);
            cursor = edit.end;
        }
        changed.extend_from_slice(&data[cursor..scope.end]);
        let mut dict = doc.get_object(*id)?.as_stream()?.dict.clone();
        dict.remove(b"Filter");
        dict.remove(b"DecodeParms");
        let mut stream = Stream::new(dict, changed);
        if doc.version.as_str() >= "1.2" {
            stream.compress()?;
        }
        ensure!(
            max_id < MAX_OBJECT_NUMBER,
            "PDF object number exceeds the supported range"
        );
        max_id += 1;
        *id = (max_id, 0);
        new_streams.push((*id, stream));
    }
    ensure!(
        remaining.next().is_none(),
        "Text edit could not be mapped to a content stream"
    );
    let contents = if was_array {
        Object::Array(ids.into_iter().map(Object::Reference).collect())
    } else {
        Object::Reference(ids[0])
    };
    Ok(Some(PageEdit {
        contents,
        new_streams,
        count,
    }))
}

fn push_hex(to: &mut Vec<u8>, bytes: &[u8]) -> Result<()> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    ensure!(
        to.len() + 2 * bytes.len() < MAX_PAGE_CONTENT,
        "Replacement text is too large"
    );
    for &c in bytes {
        to.push(HEX[(c >> 4) as usize]);
        to.push(HEX[(c & 15) as usize]);
    }
    Ok(())
}

fn append_plain(doc: &Document, stream: &Stream, page: &mut Vec<u8>) -> Result<()> {
    ensure!(
        !stream.dict.has(b"F"),
        "External PDF content streams cannot be edited"
    );
    let filter = stream.dict.get_deref(b"Filter", doc).ok();
    if let Ok(params) = stream.dict.get_deref(b"DecodeParms", doc) {
        let empty = |param: &Object| {
            matches!(param, Object::Null) || param.as_dict().is_ok_and(Dictionary::is_empty)
        };
        ensure!(
            empty(params) || params.as_array().is_ok_and(|a| a.iter().all(empty)),
            "PDF content stream uses decode parameters this editor cannot safely handle"
        );
    }
    let left = MAX_PAGE_CONTENT - page.len();
    ensure!(
        stream.content.len() <= MAX_PAGE_CONTENT,
        "Encoded PDF page content is too large"
    );
    let mut filters = Vec::new();
    match filter {
        None | Some(Object::Null) => {}
        Some(Object::Array(items)) => {
            for item in items {
                filters.push(doc.dereference(item)?.1.as_name()?);
            }
        }
        Some(value) => filters.push(value.as_name()?),
    }
    let compressed = match filters.as_slice() {
        [] => {
            ensure!(
                stream.content.len() <= left,
                "PDF page content is too large"
            );
            page.extend_from_slice(&stream.content);
            return Ok(());
        }
        [b"FlateDecode"] => None,
        [b"ASCII85Decode", b"FlateDecode"] => Some(ascii85(&stream.content)?),
        _ => bail!("Text replacement does not support this PDF content filter"),
    };
    let input = compressed.as_deref().unwrap_or(&stream.content);
    inflate_page_stream(input, page, left)
}

fn inflate_page_stream(input: &[u8], page: &mut Vec<u8>, cap: usize) -> Result<()> {
    let mut decoder = Decompress::new(true);
    let mut buffer = [0_u8; 8192];
    let mut added = 0_usize;
    loop {
        let before_in = decoder.total_in();
        let before_out = decoder.total_out();
        // One additional byte distinguishes a page that fits exactly from
        // oversized data without allocating the full decoded size.
        let limit = buffer.len().min(cap - added + 1);
        let status = decoder.decompress(
            &input[before_in as usize..],
            &mut buffer[..limit],
            FlushDecompress::None,
        )?;
        let produced = (decoder.total_out() - before_out) as usize;
        added += produced;
        ensure!(added <= cap, "Decoded PDF page content is too large");
        page.extend_from_slice(&buffer[..produced]);
        if status == Status::StreamEnd {
            ensure!(
                decoder.total_in() == input.len() as u64,
                "Unexpected trailing compressed PDF data"
            );
            return Ok(());
        }
        ensure!(
            produced != 0 || decoder.total_in() != before_in,
            "Incomplete compressed PDF page content"
        );
    }
}

fn ascii85(input: &[u8]) -> Result<Vec<u8>> {
    let mut bytes = input.iter().copied().filter(|c| !is_space(*c));
    let mut out = Vec::new();
    let (mut value, mut n) = (0_u32, 0_u8);
    loop {
        match bytes.next() {
            Some(b'~') => {
                ensure!(
                    bytes.next() == Some(b'>') && bytes.next().is_none(),
                    "Invalid ASCII85 end marker"
                );
                break;
            }
            Some(b'z') if n == 0 => {
                ensure!(
                    out.len() <= MAX_PAGE_CONTENT - 4,
                    "Decoded PDF page content is too large"
                );
                out.extend_from_slice(&[0; 4]);
            }
            Some(c @ b'!'..=b'u') => {
                value = a85_add(value, c - b'!')?;
                n += 1;
                if n == 5 {
                    ensure!(
                        out.len() <= MAX_PAGE_CONTENT - 4,
                        "Decoded PDF page content is too large"
                    );
                    out.extend_from_slice(&value.to_be_bytes());
                    (value, n) = (0, 0);
                }
            }
            _ => bail!("Invalid ASCII85 PDF content"),
        }
    }
    ensure!(n != 1, "Invalid partial ASCII85 sequence");
    if n > 1 {
        for _ in n..5 {
            value = a85_add(value, 84)?;
        }
        ensure!(
            out.len() + n as usize - 1 <= MAX_PAGE_CONTENT,
            "Decoded PDF page content is too large"
        );
        out.extend_from_slice(&value.to_be_bytes()[..n as usize - 1]);
    }
    Ok(out)
}

fn a85_add(value: u32, next: u8) -> Result<u32> {
    value
        .checked_mul(85)
        .and_then(|v| v.checked_add(next.into()))
        .context("Invalid ASCII85 digit")
}

#[derive(Clone, Copy)]
enum Encoding {
    Standard,
    WinAnsi,
}

impl Encoding {
    fn maps_ascii(self, byte: u8) -> bool {
        (b' '..=b'~').contains(&byte)
            && (!matches!(self, Self::Standard) || !matches!(byte, b'\'' | b'\x60'))
    }

    fn ascii_or_null(self, byte: u8) -> u8 {
        if self.maps_ascii(byte) {
            byte
        } else {
            0
        }
    }
}

#[derive(Clone)]
struct State {
    font: Option<Vec<u8>>,
    render_mode: i64,
}

struct Segment {
    range: Range<usize>,
    bytes: Vec<u8>,
    encoding: Encoding,
}

impl Segment {
    fn searchable(&self) -> Result<String> {
        let bytes = self
            .bytes
            .iter()
            .map(|&b| self.encoding.ascii_or_null(b))
            .collect();
        Ok(String::from_utf8(bytes)?)
    }
}

fn resource<'a>(
    doc: &'a Document,
    resources: Option<&'a Dictionary>,
    category: &[u8],
    name: &[u8],
) -> Result<&'a Object> {
    Ok(resources
        .context("PDF page has no resources")?
        .get_deref(category, doc)?
        .as_dict()?
        .get_deref(name, doc)?)
}

fn font_encoding(doc: &Document, resources: Option<&Dictionary>, name: &[u8]) -> Result<Encoding> {
    let font = resource(doc, resources, b"Font", name)?.as_dict()?;
    let named = |key| font.get_deref(key, doc).and_then(Object::as_name);
    ensure!(
        named(b"Subtype")? == b"Type1"
            && matches!(
                named(b"BaseFont")?,
                b"Courier" | b"Courier-Bold" | b"Courier-Oblique" | b"Courier-BoldOblique"
                    | b"Helvetica" | b"Helvetica-Bold" | b"Helvetica-Oblique" | b"Helvetica-BoldOblique"
                    | b"Times-Roman" | b"Times-Bold" | b"Times-Italic" | b"Times-BoldItalic"
            )
            && ![b"ToUnicode".as_slice(), b"FontDescriptor", b"Widths", b"FontMatrix"].iter().any(|key| font.has(key)),
        "Unsupported PDF font: text editing requires a standard Latin Type 1 font, with no embedded font or character map"
    );
    Ok(match font.get(b"Encoding") {
        Err(_) => Encoding::Standard,
        Ok(value) => match doc.dereference(value)?.1.as_name().ok() {
            Some(b"StandardEncoding") => Encoding::Standard,
            Some(b"WinAnsiEncoding") => Encoding::WinAnsi,
            _ => bail!("Unsupported PDF font encoding (only StandardEncoding and WinAnsiEncoding are supported)"),
        },
    })
}

fn scan_text(doc: &Document, resources: Option<&Dictionary>, data: &[u8]) -> Result<Vec<Segment>> {
    let mut lexer = Lexer::new(data);
    let mut state = State {
        font: None,
        render_mode: 0,
    };
    let mut stack = Vec::new();
    let mut in_text = false;
    let mut args = Vec::new();
    let mut segments = Vec::new();
    while let Some(token) = lexer.next(0)? {
        let TokenKind::Atom(op) = token.kind else {
            args.push(token);
            ensure!(args.len() <= 64, "Too many PDF content operands");
            continue;
        };
        if matches!(op, b"true" | b"false" | b"null") || number(op) {
            args.push(token);
            ensure!(args.len() <= 64, "Too many PDF content operands");
            continue;
        }
        match op {
            b"q" => {
                ensure!(
                    args.is_empty() && stack.len() < 256,
                    "Invalid PDF graphics state"
                );
                stack.push(state.clone());
            }
            b"Q" => {
                ensure!(args.is_empty(), "Unexpected PDF graphics state operands");
                state = stack.pop().context("Unbalanced PDF graphics state")?;
            }
            b"BT" | b"ET" => {
                ensure!(
                    args.is_empty() && in_text == (op == b"ET"),
                    "Unbalanced PDF text object"
                );
                in_text = !in_text;
            }
            b"Tf" => {
                ensure!(
                    args.len() == 2 && args[1].is_number(),
                    "Invalid PDF font selection"
                );
                state.font = Some(args[0].name()?.to_vec());
            }
            b"Tr" => {
                ensure!(args.len() == 1, "Invalid PDF text render mode");
                state.render_mode = args[0].integer()?;
                ensure!(
                    (0..=7).contains(&state.render_mode),
                    "Invalid PDF text render mode"
                );
            }
            b"Do" => {
                ensure!(args.len() == 1, "Invalid PDF XObject reference");
                let xobject = resource(doc, resources, b"XObject", args[0].name()?)?.as_stream()?;
                ensure!(
                    xobject.dict.get_deref(b"Subtype", doc)?.as_name()? == b"Image",
                    "Page draws a Form XObject; text in embedded forms can't be safely edited"
                );
            }
            b"gs" => {
                ensure!(args.len() == 1, "Invalid PDF graphics state reference");
                let gs = resource(doc, resources, b"ExtGState", args[0].name()?)?.as_dict()?;
                ensure!(
                    !gs.has(b"Font"),
                    "PDF graphics state overrides the text font"
                );
            }
            b"Tj" | b"TJ" | b"'" | b"\"" => {
                ensure!(in_text, "Text-show operator outside a PDF text object");
                ensure!(
                    state.render_mode <= 2,
                    "Invisible or clipping PDF text cannot be safely edited"
                );
                let font = state
                    .font
                    .as_deref()
                    .context("PDF text has no font selected")?;
                let encoding = font_encoding(doc, resources, font)?;
                if op == b"TJ" {
                    ensure!(args.len() == 1, "Invalid PDF TJ operand");
                    let TokenKind::Array(members) = args.pop().unwrap().kind else {
                        bail!("Invalid PDF TJ array");
                    };
                    for member in members {
                        if !member.is_number() {
                            add_segment(member, encoding, &mut segments)?;
                        }
                    }
                } else {
                    ensure!(
                        (op == b"\""
                            && args.len() == 3
                            && args[0].is_number()
                            && args[1].is_number())
                            || (op != b"\"" && args.len() == 1),
                        "Invalid PDF text-show operand"
                    );
                    add_segment(args.pop().unwrap(), encoding, &mut segments)?;
                }
            }
            b"BI" | b"ID" | b"EI" => bail!("Inline images prevent a safe edit of this page"),
            b"BDC" | b"DP" => {
                bail!("Marked PDF content with alternate or tagged text is not supported")
            }
            // These operators do not change the selected font or encode text. Their
            // original bytes, including transform and positioning values, are retained.
            b"cm" | b"w" | b"J" | b"j" | b"M" | b"d" | b"ri" | b"i" | b"m" | b"l" | b"c" | b"v"
            | b"y" | b"h" | b"re" | b"S" | b"s" | b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b"
            | b"b*" | b"n" | b"W" | b"W*" | b"CS" | b"cs" | b"SC" | b"SCN" | b"sc" | b"scn"
            | b"G" | b"g" | b"RG" | b"rg" | b"K" | b"k" | b"sh" | b"MP" | b"BMC" | b"EMC"
            | b"BX" | b"EX" | b"Tc" | b"Tw" | b"Tz" | b"TL" | b"Ts" | b"Td" | b"TD" | b"Tm"
            | b"T*" => {}
            _ => bail!(
                "Unsupported PDF page operator {}",
                String::from_utf8_lossy(op)
            ),
        }
        args.clear();
    }
    ensure!(
        args.is_empty() && !in_text && stack.is_empty(),
        "Incomplete PDF page content"
    );
    Ok(segments)
}

fn add_segment(token: Token<'_>, encoding: Encoding, segments: &mut Vec<Segment>) -> Result<()> {
    let TokenKind::Text(bytes) = token.kind else {
        bail!("Invalid PDF text string");
    };
    if !bytes.is_empty() {
        ensure!(
            segments.len() < 262_144,
            "PDF page has too many text strings"
        );
        segments.push(Segment {
            range: token.range,
            bytes,
            encoding,
        });
    }
    Ok(())
}

/// A streaming prefix matcher detects matches that straddle operands without
/// allocating another full copy of the text or rescanning long repeated strings.
struct Pattern<'a> {
    bytes: &'a [u8],
    fallback: Vec<usize>,
}

impl<'a> Pattern<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        let mut matcher = Self {
            bytes,
            fallback: vec![0; bytes.len()],
        };
        let mut n = 0;
        for i in 1..bytes.len() {
            n = matcher.advance(n, bytes[i]);
            matcher.fallback[i] = n;
        }
        matcher
    }

    fn advance(&self, mut n: usize, byte: u8) -> usize {
        while n > 0 && (n == self.bytes.len() || self.bytes[n] != byte) {
            n = self.fallback[n - 1];
        }
        n + usize::from(self.bytes[n] == byte)
    }

    fn spans_segments(&self, segments: &[Segment], with_space: bool) -> bool {
        let (mut n, mut previous_space) = (0, true);
        for s in segments {
            let first_space = s.bytes[0] == b' ';
            if with_space && !previous_space && !first_space {
                n = self.advance(n, b' ');
                if n == self.bytes.len() {
                    return true;
                }
            }
            for (i, &byte) in s.bytes.iter().enumerate() {
                n = self.advance(n, s.encoding.ascii_or_null(byte));
                if n == self.bytes.len() && i + 1 < n {
                    return true;
                }
            }
            previous_space = s.bytes.last() == Some(&b' ');
        }
        false
    }
}

struct Lexer<'a> {
    data: &'a [u8],
    at: usize,
    tokens: usize,
}

struct Token<'a> {
    range: Range<usize>,
    kind: TokenKind<'a>,
}

enum TokenKind<'a> {
    Atom(&'a [u8]),
    Name(Vec<u8>),
    Text(Vec<u8>),
    Array(Vec<Token<'a>>),
    Dictionary,
}

impl Token<'_> {
    fn is_number(&self) -> bool {
        matches!(self.kind, TokenKind::Atom(bytes) if number(bytes))
    }

    fn integer(&self) -> Result<i64> {
        match self.kind {
            TokenKind::Atom(bytes) => Ok(std::str::from_utf8(bytes)?.parse()?),
            _ => bail!("Expected PDF integer"),
        }
    }

    fn name(&self) -> Result<&[u8]> {
        match &self.kind {
            TokenKind::Name(name) => Ok(name),
            _ => bail!("Expected PDF name"),
        }
    }
}

impl<'a> Lexer<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            at: 0,
            tokens: 0,
        }
    }

    fn next(&mut self, depth: usize) -> Result<Option<Token<'a>>> {
        ensure!(depth <= 24, "Excessively nested PDF content operands");
        self.skip_space();
        let start = self.at;
        let Some(byte) = self.take() else {
            return Ok(None);
        };
        ensure!(
            self.tokens < MAX_TOKENS,
            "PDF page content has too many tokens"
        );
        self.tokens += 1;
        let kind = match byte {
            b'(' => TokenKind::Text(self.literal()?),
            b'<' if self.peek() == Some(b'<') => {
                self.at += 1;
                loop {
                    self.skip_space();
                    if self.data[self.at..].starts_with(b">>") {
                        self.at += 2;
                        break;
                    }
                    self.next(depth + 1)?
                        .context("Unterminated PDF dictionary")?
                        .name()?;
                    self.next(depth + 1)?
                        .context("Missing PDF dictionary value")?;
                }
                TokenKind::Dictionary
            }
            b'<' => TokenKind::Text(self.hex_string()?),
            b'[' => {
                let mut items = Vec::new();
                loop {
                    self.skip_space();
                    if self.peek() == Some(b']') {
                        self.at += 1;
                        break;
                    }
                    ensure!(items.len() < 262_144, "PDF content array is too large");
                    items.push(self.next(depth + 1)?.context("Unterminated PDF array")?);
                }
                TokenKind::Array(items)
            }
            b'/' => {
                let mut name = Vec::new();
                while self.peek().is_some_and(is_regular) {
                    let c = self.take().unwrap();
                    if c == b'#' {
                        let high = self
                            .take()
                            .and_then(hex)
                            .context("Invalid escaped PDF name")?;
                        let low = self
                            .take()
                            .and_then(hex)
                            .context("Invalid escaped PDF name")?;
                        name.push((high << 4) | low);
                    } else {
                        name.push(c);
                    }
                }
                TokenKind::Name(name)
            }
            b')' | b']' | b'>' | b'{' | b'}' => bail!("Unexpected delimiter in PDF content"),
            _ => {
                while self.peek().is_some_and(is_regular) {
                    self.at += 1;
                }
                TokenKind::Atom(&self.data[start..self.at])
            }
        };
        Ok(Some(Token {
            range: start..self.at,
            kind,
        }))
    }

    fn literal(&mut self) -> Result<Vec<u8>> {
        let mut nesting = 1_usize;
        let mut out = Vec::new();
        while let Some(c) = self.take() {
            match c {
                b'(' => {
                    nesting += 1;
                    out.push(c);
                }
                b')' => {
                    nesting -= 1;
                    if nesting == 0 {
                        return Ok(out);
                    }
                    out.push(c);
                }
                b'\r' => {
                    self.skip_lf();
                    out.push(b'\n');
                }
                b'\\' => match self.take().context("Unterminated PDF string escape")? {
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'b' => out.push(8),
                    b'f' => out.push(12),
                    b'\r' => self.skip_lf(),
                    b'\n' => {}
                    c @ b'0'..=b'7' => {
                        let mut value = c - b'0';
                        for _ in 0..2 {
                            match self.peek() {
                                Some(next @ b'0'..=b'7') => {
                                    self.at += 1;
                                    value = value.wrapping_mul(8).wrapping_add(next - b'0');
                                }
                                _ => break,
                            }
                        }
                        out.push(value);
                    }
                    c => out.push(c),
                },
                _ => out.push(c),
            }
        }
        bail!("Unterminated PDF literal string")
    }

    fn hex_string(&mut self) -> Result<Vec<u8>> {
        let (mut bytes, mut first) = (Vec::new(), None);
        while let Some(c) = self.take() {
            if c == b'>' {
                if let Some(high) = first {
                    bytes.push(high << 4);
                }
                return Ok(bytes);
            }
            if is_space(c) {
                continue;
            }
            let digit = hex(c).context("Invalid PDF hex string digit")?;
            if let Some(high) = first.take() {
                bytes.push((high << 4) | digit);
            } else {
                first = Some(digit);
            }
        }
        bail!("Unterminated PDF hex string")
    }

    fn skip_space(&mut self) {
        while let Some(c) = self.peek() {
            if is_space(c) {
                self.at += 1;
            } else if c == b'%' {
                while self.peek().is_some_and(|b| !matches!(b, b'\r' | b'\n')) {
                    self.at += 1;
                }
            } else {
                break;
            }
        }
    }

    fn skip_lf(&mut self) {
        if self.peek() == Some(b'\n') {
            self.at += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.data.get(self.at).copied()
    }

    fn take(&mut self) -> Option<u8> {
        let v = self.peek()?;
        self.at += 1;
        Some(v)
    }
}

fn is_space(c: u8) -> bool {
    matches!(c, 0 | b'\t' | b'\n' | 12 | b'\r' | b' ')
}

fn is_regular(c: u8) -> bool {
    !is_space(c) && !b"()<>[]{}/%".contains(&c)
}

fn hex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn number(mut bytes: &[u8]) -> bool {
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        bytes = &bytes[1..];
    }
    let (mut dot, mut digit) = (false, false);
    for &b in bytes {
        if b.is_ascii_digit() {
            digit = true;
        } else if b == b'.' && !dot {
            dot = true;
        } else {
            return false;
        }
    }
    digit
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::ZlibEncoder, Compression};
    use lopdf::dictionary;
    use std::{fs, io::Write};
    use tempfile::tempdir;

    fn fixture(content: &[&[u8]], encoding: &str) -> Document {
        let mut doc = Document::with_version("1.7");
        let parent = doc.new_object_id();
        let font = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica", "Encoding" => encoding
        });
        let resources = doc.add_object(dictionary! { "Font" => dictionary! { "F1" => font } });
        let contents = content
            .iter()
            .map(|s| {
                doc.add_object(Stream::new(dictionary! {}, s.to_vec()))
                    .into()
            })
            .collect::<Vec<Object>>();
        let mut kids = Vec::new();
        for _ in 0..2 {
            let id = doc.add_object(dictionary! {
                "Type" => "Page", "Parent" => parent, "Contents" => contents.clone()
            });
            kids.push(id.into());
        }
        doc.set_object(
            parent,
            dictionary! {
                "Type" => "Pages", "Count" => 2, "Kids" => kids,
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => resources
            },
        );
        let root = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => parent });
        doc.trailer.set("Root", root);
        doc
    }

    #[test]
    fn edits_tj_and_tj_array_of_shared_stream_on_selected_page() -> Result<()> {
        let dir = tempdir()?;
        let input = dir.path().join("original.pdf");
        let output = dir.path().join("edited.pdf");
        let mut doc = fixture(
            &[
                b"q\n BT /F1 14 Tf 100 700 Td\n",
                br"(Abc\050x\051) Tj T* [(Abc) 25 <646566>] TJ ET Q",
            ],
            "WinAnsiEncoding",
        );
        doc.save(&input)?;
        let original = fs::read(&input)?;
        assert_eq!(replace_text(&input, &output, "Abc", "(NEW)\\'", &[2])?, 2);
        assert_eq!(fs::read(&input)?, original);
        let edited = Document::load(&output)?;
        let pages = edited.get_pages();
        assert_eq!(
            edited.get_page_contents(pages[&1])[0],
            edited.get_page_contents(pages[&2])[0]
        );
        assert_ne!(
            edited.get_page_contents(pages[&1])[1],
            edited.get_page_contents(pages[&2])[1]
        );
        assert!(edited.extract_text(&[1])?.contains("Abc(x)"));
        assert!(!edited.extract_text(&[1])?.contains("NEW"));
        assert!(edited.extract_text(&[2])?.contains("(NEW)\\'(x)"));
        assert!(!edited.extract_text(&[2])?.contains("Abc"));
        assert!(edited.extract_text(&[2])?.contains("def"));
        assert!(replace_text(&input, &output, "Abc", "X", &[]).is_err());
        Ok(())
    }

    #[test]
    fn removes_old_unshared_bytes_and_allows_empty_replacement() -> Result<()> {
        let dir = tempdir()?;
        let input = dir.path().join("original.pdf");
        let output = dir.path().join("edited.pdf");
        let mut doc = fixture(
            &[b"BT /F1 14 Tf 100 700 Td (DO_NOT_KEEP) Tj (retained) Tj ET"],
            "StandardEncoding",
        );
        let stream = doc.get_page_contents(doc.get_pages()[&1])[0];
        doc.save(&input)?;
        assert_eq!(replace_text(&input, &output, "DO_NOT_KEEP", "", &[])?, 2);
        let edited = Document::load(&output)?;
        assert!(!edited.objects.contains_key(&stream));
        for page in 1..=2 {
            let text = edited.extract_text(&[page])?;
            assert!(text.contains("retained"));
            assert!(!text.contains("DO_NOT_KEEP"));
        }
        Ok(())
    }

    #[test]
    fn refuses_split_custom_invisible_or_incomplete_text_before_saving() -> Result<()> {
        let dir = tempdir()?;
        let input = dir.path().join("original.pdf");
        let output = dir.path().join("edited.pdf");

        let failures: &[(&[u8], &str, &str, &str)] = &[
            (
                b"BT /F1 12 Tf [(Foo) 1 (bar)] TJ (Foobar) Tj ET",
                "Foobar",
                "X",
                "spans",
            ),
            (
                b"BT /F1 12 Tf (Foo) Tj (bar) Tj ET",
                "Foo bar",
                "X",
                "spans",
            ),
            (b"BT /F1 12 Tf 3 Tr (Foo) Tj ET", "Foo", "X", "Invisible"),
            (
                b"BT /F1 12 Tf (Foo) Tj ET (unfinished",
                "Foo",
                "X",
                "Unterminated",
            ),
            (b"BT /F1 12 Tf (Foo) Tj ET BI", "Foo", "X", "Inline"),
            (b"BT /F1 12 Tf (Foo) Tj ET", "Foo", "Foo's", "apostrophe"),
            (b"BT /F1 12 Tf (Foo) Tj ET", "Nu", "X", "No editable match"),
        ];
        for &(content, query, replacement, message) in failures {
            fixture(&[content], "StandardEncoding").save(&input)?;
            let before = fs::read(&input)?;
            let e = replace_text(&input, &output, query, replacement, &[]).unwrap_err();
            assert!(format!("{e:#}").contains(message), "{e:#}");
            assert!(!output.exists());
            assert_eq!(fs::read(&input)?, before);
        }
        fixture(&[b"BT /F1 12 Tf (Foo) Tj ET"], "MacExpertEncoding").save(&input)?;
        let err = replace_text(&input, &output, "Foo", "X", &[]).unwrap_err();
        assert!(format!("{err:#}").contains("font encoding"));
        assert!(!output.exists());
        Ok(())
    }

    #[test]
    fn compression_reader_is_bounded_and_checks_end_markers() -> Result<()> {
        let payload = b"BT /F1 12 Tf (a) Tj ET";
        let mut compressor = ZlibEncoder::new(Vec::new(), Compression::default());
        compressor.write_all(payload)?;
        let mut compressed = compressor.finish()?;
        let mut page = Vec::new();
        inflate_page_stream(&compressed, &mut page, payload.len())?;
        assert_eq!(page, payload);
        assert!(inflate_page_stream(&compressed, &mut Vec::new(), payload.len() - 1).is_err());
        assert!(
            inflate_page_stream(&compressed[..compressed.len() - 1], &mut Vec::new(), 100).is_err()
        );
        compressed.push(0);
        assert!(inflate_page_stream(&compressed, &mut Vec::new(), 100).is_err());
        assert_eq!(ascii85(b"z z ~>")?, [0; 8]);
        assert_eq!(ascii85(b"87cURD]j7BEbo80~>")?, b"Hello world!");
        assert!(ascii85(b"uuuuu~>").is_err());
        assert!(ascii85(b"!~>").is_err());
        Ok(())
    }

    #[test]
    fn text_lexer_preserves_escape_and_whitespace_meanings() -> Result<()> {
        let mut l = Lexer::new(b"(a\\055(x\\)y)\\\r\nb\r\nc) <7 8 7> /F#31 % comment no newline");
        let TokenKind::Text(first) = l.next(0)?.unwrap().kind else {
            panic!()
        };
        assert_eq!(first, b"a-(x)y)b\nc");
        let TokenKind::Text(second) = l.next(0)?.unwrap().kind else {
            panic!()
        };
        assert_eq!(second, b"xp");
        assert_eq!(l.next(0)?.unwrap().name()?, b"F1");
        assert!(l.next(0)?.is_none());
        Ok(())
    }
}

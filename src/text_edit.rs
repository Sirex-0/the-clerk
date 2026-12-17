//! Edit searchable text, never a visual overlay. Restricted to known simple
//! encodings and verified embedded TrueType glyphs. No reflow or redaction.

use anyhow::{bail, ensure, Context, Result};
use flate2::{Decompress, FlushDecompress, Status};
use lopdf::{Dictionary, Document, Object, ObjectId, Stream};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::Read,
    ops::Range,
    path::Path,
    rc::Rc,
};
use ttf_parser::{Face, GlyphId, PlatformId};

use crate::{edit, optimize::live_objects};

mod geometry;
pub use geometry::{page_text_runs, PageRuns, TextRun};

const MAX_PAGE_CONTENT: usize = 16 * 1024 * 1024;
const MAX_TOKENS: usize = 524_288;
const MAX_TEXT: usize = 256;
const MAX_OBJECT_NUMBER: u32 = 8_388_607;
const MAX_DIRECT_PDF: u64 = 128 * 1024 * 1024;

/// The direct-edit catalog's address of one whole PDF text-show operand.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextTarget {
    /// One-based page number in the original file.
    pub page: u32,
    pub stream_id: ObjectId,
    /// Offset of the opening string or array delimiter in the *decoded* stream.
    pub operand_offset: usize,
    pub original: String,
    /// SHA-256 of the exact PDF snapshot used to calculate this target.
    pub document_sha256: [u8; 32],
}

struct PageEdit {
    contents: Object,
    new_streams: Vec<(ObjectId, Stream)>,
    count: usize,
}

/// Save a copy with exactly the clicked, still-current text operand replaced.
/// Only full, independently positioned text-show instructions are eligible.
/// This does not reflow surrounding text or place an overlay on the page.
pub fn replace_text_at(
    input: &Path,
    output: &Path,
    target: &TextTarget,
    replacement: &str,
) -> Result<()> {
    ensure!(
        !target.original.trim().is_empty() && direct_text_safe(&target.original),
        "The selected text is not an editable text run"
    );
    ensure!(
        direct_text_safe(replacement),
        "Replacement text must be at most {MAX_TEXT} characters, without control characters"
    );
    ensure!(target.original != replacement, "The text has not changed");
    ensure!(
        !output.try_exists()?,
        "Output already exists: {}",
        output.display()
    );

    let (mut doc, pages, sha256) = direct_open(input)?;
    ensure!(
        sha256 == target.document_sha256,
        "The PDF changed after preview. Refresh and select the text again"
    );
    let page = edit::selection(&pages, &[target.page])?[0];
    let content = page_content(&doc, page)?.context("This PDF page has no editable text")?;
    let mut streams = content
        .ids
        .iter()
        .zip(&content.ranges)
        .filter(|(id, _)| **id == target.stream_id);
    let (_, scope) = streams
        .next()
        .context("Cannot locate the selected PDF text")?;
    ensure!(
        streams.next().is_none(),
        "The selected content stream occurs more than once on this page"
    );
    scope
        .start
        .checked_add(target.operand_offset)
        .filter(|offset| scope.contains(offset))
        .context("Cannot locate the selected PDF text")?;
    let (range, bytes) = geometry::replacement_patch(&doc, page, &content, target, replacement)?;
    ensure!(
        content.data.len() - range.len() + bytes.len() <= MAX_PAGE_CONTENT,
        "Edited page content is too large"
    );
    let plan = rewrite_streams(&doc, content, vec![(range, bytes)], 1)?;
    apply_page_edit(&mut doc, page, plan)?;
    let live = live_objects(&doc)?;
    doc.objects.retain(|id, _| live.contains(id));
    ensure!(
        direct_fingerprint(input)? == sha256,
        "The PDF changed while editing. Refresh and select the text again"
    );
    edit::save(doc, output, pages.len())
}

fn direct_text_safe(text: &str) -> bool {
    text.chars().count() <= MAX_TEXT
        && !text.chars().any(|ch| {
            ch.is_control()
                || matches!(ch,
                    '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                    | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fffd}'
                )
        })
}

fn direct_source(path: &Path) -> Result<std::io::Take<File>> {
    let source = File::open(path).with_context(|| format!("Cannot read {}", path.display()))?;
    let meta = source.metadata()?;
    ensure!(
        meta.is_file() && (1..=MAX_DIRECT_PDF).contains(&meta.len()),
        "Direct text editing supports PDF files up to 128 MiB"
    );
    Ok(source.take(MAX_DIRECT_PDF + 1))
}

/// Hash a bounded input file for direct-edit catalog/preview freshness checks.
/// For exact render synchronization, hash and render the same private snapshot.
pub fn direct_fingerprint(path: &Path) -> Result<[u8; 32]> {
    let mut file = direct_source(path)?;
    let mut buffer = [0; 64 * 1024];
    let mut sha = Sha256::new();
    let mut total = 0_u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        total += read as u64;
        ensure!(
            total <= MAX_DIRECT_PDF,
            "PDF grew beyond the direct-edit limit"
        );
        sha.update(&buffer[..read]);
    }
    Ok(sha.finalize().into())
}

fn direct_open(path: &Path) -> Result<(Document, Vec<ObjectId>, [u8; 32])> {
    // Compute the digest and parse the *same* bytes. Reopening the path to
    // parse could otherwise associate the user's selection with another file.
    let mut bytes = Vec::new();
    direct_source(path)?.read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_DIRECT_PDF,
        "PDF grew beyond the direct-edit limit"
    );
    let sha256 = Sha256::digest(&bytes).into();
    let mut doc = Document::load_mem(&bytes).context("Cannot read this PDF")?;
    ensure!(
        !doc.trailer.has(b"Encrypt") && doc.encryption_state.is_none(),
        "Unlock this PDF before editing its text"
    );
    let catalog = doc.catalog()?;
    ensure!(
        !catalog.has(b"Perms"),
        "Editing this PDF could invalidate a digital signature"
    );
    ensure!(
        !catalog.has(b"AcroForm")
            && !catalog.has(b"OCProperties")
            && !catalog.has(b"StructTreeRoot"),
        "Direct text editing does not support interactive forms, layered, or tagged PDFs"
    );
    let expected = catalog
        .get_deref(b"Pages", &doc)?
        .as_dict()?
        .get_deref(b"Count", &doc)?
        .as_i64()?;
    let live = live_objects(&doc)?;
    doc.objects.retain(|id, _| live.contains(id));
    doc.max_id = doc.objects.keys().next_back().context("Empty PDF")?.0;
    doc.trailer.remove(b"XRefStm");
    let mut seen = HashSet::new();
    let mut pages = Vec::new();
    for id in doc.page_iter() {
        ensure!(seen.insert(id), "Duplicate page in the PDF page tree");
        pages.push(id);
    }
    ensure!(
        !pages.is_empty() && pages.len() as i64 == expected,
        "Empty or damaged PDF page tree"
    );
    Ok((doc, pages, sha256))
}

/// Replace case-sensitive, literal Unicode text in selected one-based pages.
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
            .all(|s| s.chars().count() <= MAX_TEXT && !s.chars().any(char::is_control)),
        "Find and replacement text must each be at most {MAX_TEXT} characters, without control characters"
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
    let mut fonts = FontCache::new();
    for (index, id) in selected.into_iter().enumerate() {
        let number = pages
            .get(index)
            .map_or(index + 1, |&number| number as usize);
        let plan = edit_page(&doc, id, from, to, &mut fonts)
            .with_context(|| format!("Cannot edit page {number}"))?;
        if let Some(plan) = plan {
            count = count
                .checked_add(plan.count)
                .context("Too many replacements")?;
            apply_page_edit(&mut doc, id, plan)?;
        }
    }
    ensure!(
        count > 0,
        "No editable match. Check exact case and spaces. Scanned, outlined, or unsupported text cannot be replaced"
    );

    // Pages can share a content stream. Use a separate stream for each edited
    // occurrence, then drop originals unless another live object still uses them.
    let live = live_objects(&doc)?;
    doc.objects.retain(|id, _| live.contains(id));
    edit::save(doc, output, all.len())?;
    Ok(count)
}

struct PageContent {
    ids: Vec<ObjectId>,
    ranges: Vec<Range<usize>>,
    data: Vec<u8>,
    was_array: bool,
}

fn page_content(doc: &Document, page: ObjectId) -> Result<Option<PageContent>> {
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

    Ok(Some(PageContent {
        ids,
        ranges,
        data,
        was_array,
    }))
}

fn edit_page(
    doc: &Document,
    page: ObjectId,
    from: &str,
    to: &str,
    fonts: &mut FontCache,
) -> Result<Option<PageEdit>> {
    let Some(content) = page_content(doc, page)? else {
        return Ok(None);
    };
    let data = &content.data;

    let resources = edit::inherited(doc, page, b"Resources")?
        .map(|v| doc.dereference(v).and_then(|(_, v)| v.as_dict()))
        .transpose()?;
    let pattern = Pattern::new(from.as_bytes());
    let segments = coalesce_tj_matches(
        scan_text(doc, resources, data, fonts)?,
        &content.ranges,
        &pattern,
    );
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
        let mut matches = segment
            .text
            .match_indices(from)
            .map(|(start, _)| start)
            .peekable();
        if matches.peek().is_none() {
            continue;
        }
        let encoded = segment.encoding.encode(to)?;

        let start = segment.range.start;
        let end = segment.range.end;
        let mut replacement = vec![b'<'];
        let mut copied = 0;
        for found in matches {
            let start = segment.source_offset(found)?;
            let end = segment.source_offset(found + from.len())?;
            push_hex(&mut replacement, &segment.bytes[copied..start])?;
            push_hex(&mut replacement, &encoded)?;
            copied = end;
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

    Ok(Some(rewrite_streams(doc, content, patches, count)?))
}

/// Consecutive strings in a single TJ with no displacement are equivalent to
/// one string in the same font. Join them only when a literal match actually
/// crosses a boundary. Independent shows, nonzero kerning and physical stream
/// boundaries remain untouched.
fn coalesce_tj_matches(
    segments: Vec<Segment>,
    scopes: &[Range<usize>],
    pattern: &Pattern<'_>,
) -> Vec<Segment> {
    let mut segments = segments.into_iter().peekable();
    let mut result = Vec::new();
    while let Some(first) = segments.next() {
        let group = first.tj_group;
        let scope = scopes.get(scopes.partition_point(|scope| scope.end <= first.range.start));
        let joined = |next: &Segment| {
            group.is_some()
                && group == next.tj_group
                && scope.is_some_and(|scope| next.range.end <= scope.end)
        };
        if !segments.peek().is_some_and(joined) {
            result.push(first);
            continue;
        }
        let mut run = vec![first];
        while segments.peek().is_some_and(joined) {
            run.push(segments.next().unwrap());
        }
        if !pattern.spans_segments(&run, false) {
            result.extend(run);
            continue;
        }
        let mut run = run.into_iter();
        let mut first = run.next().unwrap();
        for next in run {
            let offset = first.text.len() as u32;
            first
                .utf8_offsets
                .extend(next.utf8_offsets.into_iter().skip(1).map(|n| n + offset));
            first.text.push_str(&next.text);
            first.bytes.extend(next.bytes);
            first.range.end = next.range.end;
        }
        result.push(first);
    }
    result
}

fn apply_page_edit(doc: &mut Document, page: ObjectId, plan: PageEdit) -> Result<()> {
    for (id, stream) in plan.new_streams {
        doc.set_object(id, stream);
        doc.max_id = id.0;
    }
    doc.get_dictionary_mut(page)?.set("Contents", plan.contents);
    Ok(())
}

fn rewrite_streams(
    doc: &Document,
    content: PageContent,
    patches: Vec<(Range<usize>, Vec<u8>)>,
    count: usize,
) -> Result<PageEdit> {
    let PageContent {
        mut ids,
        ranges,
        data,
        was_array,
    } = content;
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
    Ok(PageEdit {
        contents,
        new_streams,
        count,
    })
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

/// Source codes are always one (simple fonts) or two (Identity-H) bytes.
struct Encoding {
    width: usize,
    forward: HashMap<u16, String>,
    inverse: HashMap<char, Option<u16>>,
    embedded: bool,
}

impl Encoding {
    fn encode(&self, text: &str) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(text.len() * self.width);
        for ch in text.chars() {
            let code = match self.inverse.get(&ch) {
                Some(Some(code)) => *code,
                Some(None) => bail!("The existing font has ambiguous mappings for U+{:04X}", ch as u32),
                None => bail!(
                    "The existing font does not have a verified glyph and character mapping for U+{:04X}",
                    ch as u32
                ),
            };
            out.extend_from_slice(&code.to_be_bytes()[2 - self.width..]);
        }
        Ok(out)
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
    encoding: Rc<Encoding>,
    text: String,
    utf8_offsets: Vec<u32>,
    /// Identifies a run of strings within a single TJ without a nonzero adjustment.
    tj_group: Option<usize>,
    /// An explicit positioning operator set a new text origin before this string.
    independent_start: bool,
    direct_operand: Option<DirectOperand>,
    anchored_after: bool,
}

/// A complete text show, not an arbitrary glyph fragment. For a continuous
/// array the address is the array itself and its first segment stores this.
struct DirectOperand {
    range: Range<usize>,
    parts: usize,
    array: bool,
}

fn direct_tj_group(tokens: &[Token<'_>]) -> bool {
    let is_text =
        |token: &Token<'_>| matches!(&token.kind, TokenKind::Text(bytes) if !bytes.is_empty());
    if !(2..=64).contains(&tokens.len())
        || !is_text(&tokens[0])
        || !is_text(&tokens[tokens.len() - 1])
    {
        return false;
    }
    let mut previous_adjustment = false;
    tokens.iter().all(|token| {
        if is_text(token) {
            previous_adjustment = false;
            return true;
        }
        let TokenKind::Atom(value) = token.kind else {
            return false;
        };
        // A large gap may encode a word boundary or a separate label. Only
        // regroup normal kerning, never infer missing spaces or move words
        // that the PDF positioned as visibly separate content.
        let acceptable = !previous_adjustment
            && token.is_number()
            && std::str::from_utf8(value)
                .ok()
                .and_then(|s| s.parse::<f64>().ok())
                .is_some_and(|n| n.abs() <= 150.0);
        previous_adjustment = true;
        acceptable
    })
}

impl Segment {
    fn source_offset(&self, utf8_offset: usize) -> Result<usize> {
        let code = self
            .utf8_offsets
            .binary_search(&(utf8_offset as u32))
            .ok()
            .context("The search matches only part of a ligature or multi-character glyph")?;
        Ok(code * self.encoding.width)
    }
}

fn resource<'a>(
    doc: &'a Document,
    resources: Option<&'a Dictionary>,
    category: &[u8],
    name: &[u8],
) -> Result<&'a Object> {
    Ok(doc
        .dereference(resource_reference(doc, resources, category, name)?)?
        .1)
}

fn resource_reference<'a>(
    doc: &'a Document,
    resources: Option<&'a Dictionary>,
    category: &[u8],
    name: &[u8],
) -> Result<&'a Object> {
    Ok(resources
        .context("PDF page has no resources")?
        .get_deref(category, doc)?
        .as_dict()?
        .get(name)?)
}

type FontCache = HashMap<ObjectId, Rc<Encoding>>;

fn font_encoding(
    doc: &Document,
    resources: Option<&Dictionary>,
    name: &[u8],
    cache: &mut FontCache,
) -> Result<Rc<Encoding>> {
    let (id, font) = doc.dereference(resource_reference(doc, resources, b"Font", name)?)?;
    if let Some(cached) = id.and_then(|id| cache.get(&id)) {
        return Ok(Rc::clone(cached));
    }
    let font = font.as_dict()?;
    let encoding = Rc::new(match font.get_deref(b"Subtype", doc)?.as_name()? {
        b"Type1" => type1_encoding(doc, font)?,
        b"Type0" => embedded_encoding(doc, font, true)?,
        b"TrueType" => embedded_encoding(doc, font, false)?,
        _ => bail!("Unsupported PDF font type for searchable text replacement"),
    });
    if let Some(id) = id {
        // Font aliases usually recur across pages. Keep cache memory bounded on
        // documents with hundreds of very large unique character maps.
        if cache.len() >= 24 {
            cache.clear();
        }
        cache.insert(id, Rc::clone(&encoding));
    }
    Ok(encoding)
}

fn encoding_name<'a>(doc: &'a Document, font: &'a Dictionary) -> Result<Option<&'a [u8]>> {
    if !font.has(b"Encoding") {
        return Ok(None);
    }
    match font.get_deref(b"Encoding", doc)? {
        Object::Null => Ok(None),
        Object::Name(name) => Ok(Some(name)),
        _ => bail!("Unsupported PDF font encoding dictionary"),
    }
}

fn type1_encoding(doc: &Document, font: &Dictionary) -> Result<Encoding> {
    ensure!(
        matches!(
            font.get_deref(b"BaseFont", doc)?.as_name()?,
            b"Courier" | b"Courier-Bold" | b"Courier-Oblique" | b"Courier-BoldOblique"
                | b"Helvetica" | b"Helvetica-Bold" | b"Helvetica-Oblique" | b"Helvetica-BoldOblique"
                | b"Times-Roman" | b"Times-Bold" | b"Times-Italic" | b"Times-BoldItalic"
        ) && ![b"ToUnicode".as_slice(), b"FontDescriptor", b"Widths", b"FontMatrix"].iter().any(|key| font.has(key)),
        "Unsupported PDF Type 1 font: use an unmodified Standard 14 Latin font or a supported embedded TrueType font"
    );
    let name = encoding_name(doc, font)?.unwrap_or(b"StandardEncoding");
    ensure!(
        matches!(name, b"StandardEncoding" | b"WinAnsiEncoding"),
        "Unsupported PDF font encoding"
    );
    let table = simple_table(doc, name)?;
    let mut forward = HashMap::new();
    let mut inverse = HashMap::new();
    for (code, ch) in table
        .into_iter()
        .enumerate()
        .filter_map(|(i, c)| Some((i, c?)))
    {
        forward.insert(code as u16, ch.to_string());
        // Use the canonical byte for glyph aliases (e.g. space and hyphen).
        // Some WinAnsi slots reserved by Windows are PDF bullet fallbacks.
        if ch != '•' || code == 0x95 {
            inverse.entry(ch).or_insert(Some(code as u16));
        }
    }
    Ok(Encoding {
        width: 1,
        forward,
        inverse,
        embedded: false,
    })
}

fn simple_table(doc: &Document, name: &[u8]) -> Result<[Option<char>; 256]> {
    let dummy = lopdf::dictionary! { "Type" => "Font", "Encoding" => Object::Name(name.to_vec()) };
    let lopdf::Encoding::OneByteEncoding(table) = dummy.get_font_encoding(doc)? else {
        bail!("Unsupported single-byte PDF font encoding")
    };
    Ok(table.map(|c| c.and_then(|c| char::from_u32(c.into()))))
}

fn embedded_encoding(doc: &Document, font: &Dictionary, composite: bool) -> Result<Encoding> {
    let name = encoding_name(doc, font)?;
    let actual = if composite {
        ensure!(
            name == Some(b"Identity-H"),
            "Only horizontal Identity-H composite fonts are supported"
        );
        let list = font.get_deref(b"DescendantFonts", doc)?.as_array()?;
        ensure!(list.len() == 1, "Composite font must have one descendant");
        let cid_font = doc.dereference(&list[0])?.1.as_dict()?;
        ensure!(
            cid_font.get_deref(b"Subtype", doc)?.as_name()? == b"CIDFontType2",
            "Only TrueType CIDFontType2 descendants are supported"
        );
        let collection = cid_font.get_deref(b"CIDSystemInfo", doc)?.as_dict()?;
        ensure!(
            collection.get_deref(b"Registry", doc)?.as_str()? == b"Adobe"
                && collection.get_deref(b"Ordering", doc)?.as_str()? == b"Identity",
            "Unsupported CID character collection"
        );
        cid_font
    } else {
        ensure!(
            matches!(name, None | Some(b"WinAnsiEncoding")),
            "Unsupported embedded TrueType encoding"
        );
        font
    };
    let descriptor = actual.get_deref(b"FontDescriptor", doc)?.as_dict()?;
    ensure!(
        !descriptor.has(b"FontFile") && !descriptor.has(b"FontFile3"),
        "Only embedded TrueType outlines are supported"
    );
    let program = descriptor
        .get_deref(b"FontFile2", doc)
        .context("This PDF font is not embedded")?
        .as_stream()?;
    let mut font_data = Vec::new();
    append_plain(doc, program, &mut font_data).context("Cannot decode embedded TrueType font")?;
    let face = Face::parse(&font_data, 0).context("Invalid embedded TrueType font")?;
    ensure!(
        face.tables().glyf.is_some(),
        "Embedded font lacks TrueType glyph outlines"
    );

    let width = if composite { 2 } else { 1 };
    let stream = font
        .get_deref(b"ToUnicode", doc)
        .context("The embedded font does not include a ToUnicode character map")?
        .as_stream()?;
    ensure!(
        !stream.dict.has(b"UseCMap"),
        "Inherited ToUnicode maps are not supported"
    );
    let mut cmap = Vec::new();
    append_plain(doc, stream, &mut cmap).context("Cannot decode ToUnicode map")?;
    ensure!(cmap.len() <= 2 * 1024 * 1024, "ToUnicode map is too large");
    let forward = parse_to_unicode(&cmap, width)?;

    let mut cid_gids = Vec::new();
    let remapped = if composite && actual.has(b"CIDToGIDMap") {
        match actual.get_deref(b"CIDToGIDMap", doc)? {
            Object::Name(name) if name == b"Identity" => false,
            Object::Stream(stream) => {
                append_plain(doc, stream, &mut cid_gids).context("Cannot decode CIDToGIDMap")?;
                ensure!(
                    cid_gids.len() <= 131_072 && cid_gids.len() % 2 == 0,
                    "Invalid CIDToGIDMap length"
                );
                true
            }
            _ => bail!("Unsupported CIDToGIDMap"),
        }
    } else {
        false
    };

    let (windows_table, direct, widths) = if composite {
        (None, None, None)
    } else {
        let first = font.get_deref(b"FirstChar", doc)?.as_i64()?;
        let last = font.get_deref(b"LastChar", doc)?.as_i64()?;
        let widths = font.get_deref(b"Widths", doc)?.as_array()?;
        ensure!(
            first >= 0
                && last >= first
                && last <= 255
                && widths.len() == (last - first + 1) as usize,
            "Invalid simple font character widths"
        );
        let tables = face
            .tables()
            .cmap
            .context("Embedded simple font lacks a glyph cmap")?
            .subtables;
        let flags = descriptor.get_deref(b"Flags", doc)?.as_i64()?;
        let positions = (0..tables.len())
            .map(|n| tables.get(n).context("Invalid embedded cmap subtable"))
            .collect::<Result<Vec<_>>>()?;
        if name.is_some() {
            ensure!(flags & 4 == 0, "Symbolic WinAnsi fonts are not supported");
            let mut candidates = positions
                .into_iter()
                .filter(|t| t.platform_id == PlatformId::Windows && t.encoding_id == 1);
            let win = candidates
                .next()
                .context("WinAnsi font lacks an explicit Windows Unicode glyph cmap")?;
            ensure!(candidates.next().is_none(), "Ambiguous font glyph cmap");
            (
                Some(simple_table(doc, b"WinAnsiEncoding")?),
                Some(win),
                Some((first as u16, widths)),
            )
        } else {
            // With a symbolic font containing only the Macintosh (1, 0) cmap,
            // PDF readers use the one-byte PDF code directly as its cmap input.
            // This is how ReportLab embeds custom re-encoded TTF subsets.
            ensure!(
                flags & 4 != 0
                    && flags & 32 == 0
                    && positions.len() == 1
                    && positions[0].platform_id == PlatformId::Macintosh
                    && positions[0].encoding_id == 0,
                "Unsupported symbolic TrueType cmap"
            );
            (None, Some(positions[0]), Some((first as u16, widths)))
        }
    };

    let mut inverse = HashMap::new();
    let mut has_outline = HashMap::new();
    for (&code, text) in &forward {
        let mut chars = text.chars();
        let Some(ch) = chars.next().filter(|c| !c.is_control() && *c != '\u{FFFD}') else {
            continue;
        };
        if chars.next().is_some() {
            continue; // Search can read ligatures; never synthesize them.
        }
        let gid = if let Some(table) = direct {
            let (first, widths) = widths.unwrap();
            let Some(glyph_width) = code.checked_sub(first).and_then(|i| widths.get(i as usize))
            else {
                continue;
            };
            let (_, glyph_width) = doc.dereference(glyph_width)?;
            if !matches!(glyph_width, Object::Integer(n) if *n >= 0)
                && !matches!(glyph_width, Object::Real(n) if n.is_finite() && *n >= 0.0)
            {
                continue;
            }
            if let Some(win) = windows_table {
                if win[code as usize] != Some(ch) {
                    continue; // Display encoding and searchable text disagree.
                }
                table.glyph_index(ch as u32)
            } else {
                table.glyph_index(code.into())
            }
        } else if remapped {
            let offset = code as usize * 2;
            cid_gids
                .get(offset..offset + 2)
                .map(|b| GlyphId(u16::from_be_bytes([b[0], b[1]])))
        } else {
            Some(GlyphId(code))
        };
        let Some(gid) = gid.filter(|g| g.0 > 0 && g.0 < face.number_of_glyphs()) else {
            continue;
        };
        if composite && face.glyph_index(ch).is_some_and(|actual| actual != gid) {
            continue; // An available independent Unicode cmap contradicts ToUnicode.
        }
        if !*has_outline
            .entry(gid.0)
            .or_insert_with(|| face.glyph_bounding_box(gid).is_some())
            && !(ch.is_whitespace() && face.glyph_hor_advance(gid).is_some_and(|w| w > 0))
        {
            continue;
        }
        inverse
            .entry(ch)
            .and_modify(|v| *v = None)
            .or_insert(Some(code));
    }
    Ok(Encoding {
        width,
        forward,
        inverse,
        embedded: true,
    })
}

// Parse the declarative subset of ToUnicode CMaps used by PDF text extraction;
// never run PostScript. Ambiguous, inherited, or differently sized code spaces
// are not accepted. Invalid unused Unicode destinations are left unmapped.
fn parse_to_unicode(data: &[u8], width: usize) -> Result<HashMap<u16, String>> {
    let size = 1_usize << (width * 8);
    let mut lexer = Lexer::new(data);
    let mut forward = HashMap::new();
    let mut mapped_bytes = 0_usize;
    let mut remember = |code, text: Option<String>| -> Result<()> {
        if let Some(text) = text {
            mapped_bytes += text.len();
            ensure!(
                mapped_bytes <= 2 * 1024 * 1024,
                "Expanded ToUnicode map is too large"
            );
            forward.insert(code, text);
        }
        Ok(())
    };
    let mut in_space = vec![false; size];
    let mut visited = vec![false; size];
    let (mut opened, mut closed, mut previous_count) = (false, false, None);
    while let Some(token) = lexer.next(0)? {
        let TokenKind::Atom(op) = token.kind else {
            if let TokenKind::Name(name) = token.kind {
                ensure!(
                    !matches!(
                        name.as_slice(),
                        b"begincmap"
                            | b"endcmap"
                            | b"beginbfchar"
                            | b"endbfchar"
                            | b"beginbfrange"
                            | b"endbfrange"
                            | b"begincodespacerange"
                            | b"endcodespacerange"
                            | b"usecmap"
                    ),
                    "Unexpected ToUnicode operator name"
                );
            }
            previous_count = None;
            continue;
        };

        if number(op) {
            previous_count = std::str::from_utf8(op)?.parse::<usize>().ok();
            continue;
        }
        match op {
            b"begincmap" => {
                ensure!(!opened, "Multiple ToUnicode CMaps");
                opened = true;
            }
            b"endcmap" => {
                ensure!(opened && !closed, "Unexpected endcmap");
                closed = true;
            }
            b"begincodespacerange" | b"beginbfchar" | b"beginbfrange" => {
                ensure!(opened && !closed, "ToUnicode entries outside CMap");
                let count = previous_count
                    .filter(|n| *n <= size)
                    .context("Invalid ToUnicode entry count")?;
                for _ in 0..count {
                    let start = cmap_source(lexer.cmap_token()?, data, width)?;
                    let end = if op == b"beginbfchar" {
                        start
                    } else {
                        cmap_source(lexer.cmap_token()?, data, width)?
                    };
                    ensure!(start <= end, "Reversed ToUnicode range");
                    if op == b"begincodespacerange" {
                        for value in &mut in_space[start as usize..=end as usize] {
                            ensure!(!*value, "Overlapping ToUnicode code spaces");
                            *value = true;
                        }
                        continue;
                    }
                    for value in &mut visited[start as usize..=end as usize] {
                        ensure!(!*value, "Overlapping ToUnicode character mappings");
                        *value = true;
                    }

                    let target = lexer.cmap_token()?;
                    if let TokenKind::Array(items) = target.kind {
                        ensure!(
                            op == b"beginbfrange" && items.len() == (end - start) as usize + 1,
                            "Invalid ToUnicode range array"
                        );
                        for (code, token) in (start..=end).zip(items) {
                            remember(
                                code,
                                cmap_hex(token, data)?.as_deref().and_then(cmap_target),
                            )?;
                        }
                    } else if let Some(mut base) = cmap_hex(target, data)? {
                        if base.is_empty() {
                            continue;
                        }
                        let last_index = base.len() - 1;
                        let last_byte = base[last_index];
                        for code in start..=end {
                            // ISO 32000-1 §9.10.3: only the last byte increments;
                            // it must not overflow. Some writers emit an overlong
                            // range. Its remainder cannot safely be interpreted.
                            let value = u16::from(last_byte) + (code - start);
                            if value > 255 {
                                break;
                            }
                            base[last_index] = value as u8;
                            remember(code, cmap_target(&base))?;
                        }
                    }
                }
                let end = lexer.cmap_token()?;
                let marker: &[u8] = match op {
                    b"beginbfchar" => b"endbfchar",
                    b"beginbfrange" => b"endbfrange",
                    _ => b"endcodespacerange",
                };
                ensure!(
                    matches!(end.kind, TokenKind::Atom(name) if name == marker),
                    "Invalid ToUnicode block ending"
                );
            }
            b"findresource" | b"begin" | b"end" | b"def" | b"dict" | b"dup" | b"CMapName"
            | b"currentdict" | b"defineresource" | b"pop" | b"readonly" | b"true" | b"false" => {}
            _ => bail!(
                "Unsupported ToUnicode CMap operator {}",
                String::from_utf8_lossy(op)
            ),
        }
        previous_count = None;
    }
    ensure!(
        closed && !forward.is_empty(),
        "Empty or incomplete ToUnicode CMap"
    );
    ensure!(
        visited
            .iter()
            .zip(in_space)
            .all(|(&is_mapped, in_space)| !is_mapped || in_space),
        "ToUnicode mapping is outside its code space"
    );
    Ok(forward)
}

fn cmap_source(token: Token<'_>, data: &[u8], width: usize) -> Result<u16> {
    let code = cmap_hex(token, data)?.context("Invalid hex code in ToUnicode CMap")?;
    ensure!(
        code.len() == width,
        "ToUnicode codes do not match this font's code width"
    );
    Ok(if width == 1 {
        code[0].into()
    } else {
        u16::from_be_bytes([code[0], code[1]])
    })
}

fn cmap_hex(token: Token<'_>, data: &[u8]) -> Result<Option<Vec<u8>>> {
    let TokenKind::Text(decoded) = token.kind else {
        bail!("Expected a ToUnicode hex string");
    };
    ensure!(
        data[token.range.start] == b'<',
        "Expected a ToUnicode hex string"
    );
    // A PDF content hex string can have an odd digit count, but a CMap's
    // character codes and UTF-16 destinations require complete bytes.
    Ok((data[token.range].iter().filter(|&&b| !is_space(b)).count() % 2 == 0).then_some(decoded))
}

fn cmap_target(bytes: &[u8]) -> Option<String> {
    let (units, trailing) = bytes.as_chunks::<2>();
    if units.is_empty() || !trailing.is_empty() || bytes.len() > 512 {
        return None;
    }
    let text = char::decode_utf16(units.iter().copied().map(u16::from_be_bytes))
        .collect::<std::result::Result<String, _>>()
        .ok()?;
    (!text.contains('\0') && !text.starts_with('\u{FEFF}')).then_some(text)
}

fn scan_text(
    doc: &Document,
    resources: Option<&Dictionary>,
    data: &[u8],
    cache: &mut FontCache,
) -> Result<Vec<Segment>> {
    let mut lexer = Lexer::new(data);
    let mut state = State {
        font: None,
        render_mode: 0,
    };
    let mut stack = Vec::new();
    let mut in_text = false;
    let mut args = Vec::new();
    let mut segments: Vec<Segment> = Vec::new();
    let mut pending_direct: Option<usize> = None;
    let mut independent_start = true;
    let mut decoded_bytes = MAX_PAGE_CONTENT;
    let mut page_fonts = HashMap::<Vec<u8>, Rc<Encoding>>::new();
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
                independent_start = true;
                if let Some(i) = pending_direct.take() {
                    segments[i].anchored_after = true;
                }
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
                let encoding = if let Some(known) = page_fonts.get(font) {
                    Rc::clone(known)
                } else {
                    let known = font_encoding(doc, resources, font, cache)?;
                    page_fonts.insert(font.to_vec(), Rc::clone(&known));
                    known
                };
                if let Some(i) = pending_direct.take() {
                    // A quote starts a new positioned line before showing
                    // text. A normal show continues from the earlier advance.
                    if matches!(op, b"'" | b"\"") {
                        segments[i].anchored_after = true;
                    }
                }
                let start = segments.len();
                let mut direct = None;
                if op == b"TJ" {
                    ensure!(args.len() == 1, "Invalid PDF TJ operand");
                    let operand = args.pop().unwrap();
                    let TokenKind::Array(members) = operand.kind else {
                        bail!("Invalid PDF TJ array");
                    };
                    let single =
                        members.len() == 1 && matches!(members[0].kind, TokenKind::Text(_));
                    let continuous = direct_tj_group(&members);
                    let mut group = token.range.start;
                    for member in members {
                        if member.is_number() {
                            if !member.is_exact_zero() {
                                group = member.range.start;
                            }
                        } else {
                            let next = segments.len();
                            add_segment(member, &encoding, &mut segments, &mut decoded_bytes)?;
                            if let Some(segment) = segments.get_mut(next) {
                                segment.tj_group = Some(group);
                            }
                        }
                    }
                    if single && segments.len() == start + 1 {
                        direct = Some(DirectOperand {
                            range: segments[start].range.clone(),
                            parts: 1,
                            array: false,
                        });
                    } else if continuous && segments.len() >= start + 2 {
                        direct = Some(DirectOperand {
                            range: operand.range,
                            parts: segments.len() - start,
                            array: true,
                        });
                    }
                } else {
                    if matches!(op, b"'" | b"\"") {
                        independent_start = true;
                    }
                    ensure!(
                        (op == b"\""
                            && args.len() == 3
                            && args[0].is_number()
                            && args[1].is_number())
                            || (op != b"\"" && args.len() == 1),
                        "Invalid PDF text-show operand"
                    );
                    add_segment(
                        args.pop().unwrap(),
                        &encoding,
                        &mut segments,
                        &mut decoded_bytes,
                    )?;
                    if op == b"Tj" && segments.len() == start + 1 {
                        direct = Some(DirectOperand {
                            range: segments[start].range.clone(),
                            parts: 1,
                            array: false,
                        });
                    }
                }
                if let Some(segment) = segments.get_mut(start) {
                    segment.independent_start = std::mem::take(&mut independent_start);
                }
                if let Some(direct) = direct {
                    segments[start].direct_operand = Some(direct);
                    pending_direct = Some(start);
                }
            }
            b"Td" | b"TD" | b"Tm" | b"T*" => {
                let expected = match op {
                    b"Tm" => 6,
                    b"T*" => 0,
                    _ => 2,
                };
                if in_text && args.len() == expected && args.iter().all(Token::is_number) {
                    independent_start = true;
                    if let Some(i) = pending_direct.take() {
                        segments[i].anchored_after = true;
                    }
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
            | b"BX" | b"EX" | b"Tc" | b"Tw" | b"Tz" | b"TL" | b"Ts" => {}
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

fn add_segment(
    token: Token<'_>,
    encoding: &Rc<Encoding>,
    segments: &mut Vec<Segment>,
    budget: &mut usize,
) -> Result<()> {
    let TokenKind::Text(bytes) = token.kind else {
        bail!("Invalid PDF text string");
    };
    if !bytes.is_empty() {
        ensure!(
            segments.len() < 262_144,
            "PDF page has too many text strings"
        );
        ensure!(
            bytes.len() % encoding.width == 0,
            "Incomplete encoded PDF character"
        );
        let mut utf8_offsets = Vec::with_capacity(bytes.len() / encoding.width + 1);
        let mut text = String::new();
        utf8_offsets.push(0);
        for chunk in bytes.chunks_exact(encoding.width) {
            let code = if chunk.len() == 1 {
                chunk[0].into()
            } else {
                u16::from_be_bytes([chunk[0], chunk[1]])
            };
            let decoded = match encoding.forward.get(&code) {
                Some(s) => s.as_str(),
                None if !encoding.embedded => "\0", // Undefined legacy character; never matches a query.
                None => bail!("Missing or invalid ToUnicode mapping for character code {code:04X}"),
            };
            *budget = budget
                .checked_sub(decoded.len())
                .context("Decoded PDF text is too large")?;
            text.push_str(decoded);
            utf8_offsets.push(text.len() as u32);
        }
        segments.push(Segment {
            range: token.range,
            bytes,
            encoding: Rc::clone(encoding),
            text,
            utf8_offsets,
            tj_group: None,
            independent_start: false,
            direct_operand: None,
            anchored_after: false,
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
        let (mut n, mut previous): (usize, Option<&Segment>) = (0, None);
        for s in segments {
            if s.independent_start {
                n = 0;
                previous = None;
            }
            if with_space
                && previous.is_some_and(|before| {
                    !(before.tj_group.is_some() && before.tj_group == s.tj_group)
                        && !before.text.ends_with(' ')
                        && !s.text.starts_with(' ')
                })
            {
                n = self.advance(n, b' ');
                if n == self.bytes.len() {
                    return true;
                }
            }
            for (i, byte) in s.text.bytes().enumerate() {
                n = self.advance(n, byte);
                if n == self.bytes.len() && i + 1 < n {
                    return true;
                }
            }
            previous = Some(s);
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

    fn is_exact_zero(&self) -> bool {
        // Call only on numerical tokens. Floating-point parsing could round a
        // tiny but nonzero displacement to zero.
        matches!(self.kind, TokenKind::Atom(bytes) if bytes.iter().all(|b| matches!(b, b'+' | b'-' | b'.' | b'0')))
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

    fn cmap_token(&mut self) -> Result<Token<'a>> {
        self.next(0)?.context("Incomplete ToUnicode CMap")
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

    fn target_at(
        path: &Path,
        page: u32,
        stream_index: usize,
        operand_offset: usize,
        original: &str,
    ) -> Result<TextTarget> {
        let (doc, pages, document_sha256) = direct_open(path)?;
        let content = page_content(&doc, pages[(page - 1) as usize])?.unwrap();
        Ok(TextTarget {
            page,
            stream_id: content.ids[stream_index],
            operand_offset,
            original: original.into(),
            document_sha256,
        })
    }

    fn occurrence(haystack: &[u8], needle: &[u8], i: usize) -> usize {
        haystack
            .windows(needle.len())
            .enumerate()
            .filter_map(|(p, n)| (n == needle).then_some(p))
            .nth(i)
            .expect("test fixture contains operand")
    }

    #[test]
    fn direct_edit_changes_one_duplicate_operand_on_one_shared_page() -> Result<()> {
        let dir = tempdir()?;
        let input = dir.path().join("original.pdf");
        let output = dir.path().join("selected.pdf");
        let content = b"1 0 0 1 72 680 Tm (Repeated value) Tj\n\
                        1 0 0 1 72 620 Tm [(Repeated value)] TJ\n\
                        1 0 0 1 72 560 Tm (Keep this line) Tj ET";
        fixture(&[b"BT /F1 14 Tf\n", content], "WinAnsiEncoding").save(&input)?;
        let original = fs::read(&input)?;
        let selection = target_at(
            &input,
            2,
            1,
            occurrence(content, b"(Repeated value)", 1),
            "Repeated value",
        )?;
        replace_text_at(&input, &output, &selection, "New (A)")?;
        assert_eq!(fs::read(&input)?, original);

        let doc = Document::load(&output)?;
        let pages = doc.get_pages();
        let left = doc.get_page_contents(pages[&1]);
        let right = doc.get_page_contents(pages[&2]);
        assert_eq!(left[0], right[0], "Unedited stream should still be shared");
        assert_ne!(
            left[1], right[1],
            "Selected shared stream must become a private copy"
        );
        assert_eq!(doc.extract_text(&[1])?.matches("Repeated value").count(), 2);
        let text = doc.extract_text(&[2])?;
        assert_eq!(text.matches("Repeated value").count(), 1);
        assert_eq!(text.matches("New (A)").count(), 1);
        assert!(text.contains("Keep this line"));
        assert!(replace_text_at(&input, &output, &selection, "Different").is_err());
        assert!(replace_text_at(&input, &input, &selection, "Different").is_err());
        Ok(())
    }

    #[test]
    fn direct_edit_rejects_stale_same_size_and_same_timestamp_pdf() -> Result<()> {
        let dir = tempdir()?;
        let input = dir.path().join("original.pdf");
        let output = dir.path().join("no-copy.pdf");
        let contents = b"BT /F1 12 Tf 1 0 0 1 72 650 Tm (Click this line) Tj ET\n%Tag: ABC";
        fixture(&[contents], "StandardEncoding").save(&input)?;
        let selection = target_at(
            &input,
            1,
            0,
            occurrence(contents, b"(Click this line)", 0),
            "Click this line",
        )?;
        let previous = fs::metadata(&input)?;
        let mut bytes = fs::read(&input)?;
        let pos = occurrence(&bytes, b"Tag: ABC", 0);
        bytes[pos + 7] = b'X';
        fs::write(&input, &bytes)?;
        File::options()
            .write(true)
            .open(&input)?
            .set_times(fs::FileTimes::new().set_modified(previous.modified()?))?;
        assert_eq!(fs::metadata(&input)?.len(), previous.len());
        assert_eq!(fs::metadata(&input)?.modified()?, previous.modified()?);
        let error = replace_text_at(&input, &output, &selection, "Shorter").unwrap_err();
        assert!(
            error.to_string().contains("changed after preview"),
            "{error:#}"
        );
        assert!(!output.exists());
        Ok(())
    }

    #[test]
    fn direct_edit_rejects_a_repeated_physical_stream_on_one_page() -> Result<()> {
        let dir = tempdir()?;
        let input = dir.path().join("again.pdf");
        let output = dir.path().join("no-copy.pdf");
        let contents = b"BT /F1 12 Tf 1 0 0 1 72 650 Tm (One line) Tj ET\n";
        let mut doc = fixture(&[contents], "StandardEncoding");
        let page = doc.get_pages()[&1];
        let stream = doc.get_page_contents(page)[0];
        doc.get_dictionary_mut(page)?
            .set("Contents", vec![Object::Reference(stream); 2]);
        doc.save(&input)?;
        let selection = target_at(
            &input,
            1,
            0,
            occurrence(contents, b"(One line)", 0),
            "One line",
        )?;
        let error = replace_text_at(&input, &output, &selection, "Short").unwrap_err();
        assert!(error.to_string().contains("more than once"), "{error:#}");
        assert!(!output.exists());
        Ok(())
    }

    #[test]
    fn direct_edit_refuses_neighbor_shift_width_increase_and_ambiguous_arrays() -> Result<()> {
        let dir = tempdir()?;
        let input = dir.path().join("original.pdf");
        let output = dir.path().join("no-copy.pdf");
        for contents in [
            b"BT /F1 12 Tf 1 0 0 1 72 650 Tm (IIII) Tj (Neighbor) Tj ET".as_slice(),
            b"BT /F1 12 Tf 1 0 0 1 72 650 Tm (IIII) Tj ET",
            b"BT /F1 12 Tf 1 0 0 1 72 650 Tm [(IIII) 10] TJ ET",
        ] {
            fixture(&[contents], "StandardEncoding").save(&input)?;
            let selection = target_at(&input, 1, 0, occurrence(contents, b"(IIII)", 0), "IIII")?;
            assert!(replace_text_at(&input, &output, &selection, "WWWW").is_err());
            assert!(replace_text_at(&input, &output, &selection, "I\u{202e}").is_err());
            assert!(!output.exists());
        }
        Ok(())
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
    fn replaces_literal_text_split_inside_zero_adjustment_tj_groups() -> Result<()> {
        let dir = tempdir()?;
        let input = dir.path().join("original.pdf");
        let output = dir.path().join("edited.pdf");
        let mut doc = fixture(
            &[br"BT /F1 11 Tf 30 720 Td [(The caf) 0.00 <e920> (menu) -0 ( remains) 20 ( unchanged)] TJ T* [(caf) (\351 menu)] TJ ET"],
            "WinAnsiEncoding",
        );
        doc.save(&input)?;
        let before = fs::read(&input)?;
        assert_eq!(replace_text(&input, &output, "café menu", "été", &[1])?, 2);
        assert_eq!(fs::read(&input)?, before);

        let doc = Document::load(output)?;
        let pages = doc.get_pages();
        let stream = doc.get_page_content(pages[&1])?;
        let parsed = lopdf::content::Content::decode(&stream)?;
        let shows: Vec<_> = parsed
            .operations
            .iter()
            .filter(|o| o.operator == "TJ")
            .collect();
        assert_eq!(shows.len(), 2);
        let first = shows[0].operands[0].as_array()?;
        assert_eq!(first.len(), 3, "{first:?}");
        assert_eq!(first[0].as_str()?, b"The \xe9t\xe9 remains");
        assert_eq!(first[1].as_i64()?, 20);
        assert_eq!(first[2].as_str()?, b" unchanged");
        assert_eq!(shows[1].operands[0].as_array()?[0].as_str()?, b"\xe9t\xe9");
        let original_page = doc.get_page_content(pages[&2])?;
        assert!(original_page.windows(4).any(|b| b == b"caf)"));
        Ok(())
    }

    #[test]
    fn separately_positioned_text_does_not_block_a_real_literal_match() -> Result<()> {
        let dir = tempdir()?;
        let input = dir.path().join("original.pdf");
        let output = dir.path().join("edited.pdf");
        fixture(
            &[b"BT /F1 11 Tf 30 720 Td (old title) Tj 0 -30 Td (old) Tj 0 -30 Td (title) Tj ET"],
            "WinAnsiEncoding",
        )
        .save(&input)?;
        assert_eq!(
            replace_text(&input, &output, "old title", "new title", &[])?,
            2
        );
        let doc = Document::load(output)?;
        let page = doc.get_page_content(doc.get_pages()[&1])?;
        let unchanged = b"(old) Tj 0 -30 Td (title) Tj";
        assert!(page.windows(unchanged.len()).any(|b| b == unchanged));
        assert!(!page.windows(9).any(|b| b == b"old title"));
        Ok(())
    }

    #[test]
    fn does_not_bridge_physical_content_streams_for_find_replace() -> Result<()> {
        let dir = tempdir()?;
        let input = dir.path().join("original.pdf");
        let output = dir.path().join("edited.pdf");
        fixture(
            &[b"BT /F1 11 Tf 30 720 Td [(old ) ", b" (title)] TJ ET"],
            "WinAnsiEncoding",
        )
        .save(&input)?;
        let error = replace_text(&input, &output, "old title", "new title", &[]).unwrap_err();
        assert!(format!("{error:#}").contains("spans separate PDF text strings"));
        assert!(!output.exists());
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
            (b"BT /F1 12 Tf (Foo) Tj ET", "Foo", "Foo Ж", "U+0416"),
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
    fn unicode_maps_respect_code_width_utf16_and_range_boundaries() -> Result<()> {
        let data = b"begincmap
            1 begincodespacerange <0000> <ffff> endcodespacerange
            2 beginbfchar <0010> <d83dde00> <0011> <00660069> endbfchar
            2 beginbfrange <0020> <0022> [<00e9> <03a9> <6d77>]
            <0030> <0032> <00ff> endbfrange
            endcmap";
        let map = parse_to_unicode(data, 2)?;
        assert_eq!(map[&0x10], "😀");
        assert_eq!(map[&0x11], "fi");
        assert_eq!([&map[&0x20], &map[&0x21], &map[&0x22]], ["é", "Ω", "海"]);
        assert_eq!(map[&0x30], "ÿ");
        assert!(!map.contains_key(&0x31), "Last-byte overflow is undefined");
        assert!(parse_to_unicode(data, 1).is_err());
        let colliding = data.repeat(2);
        assert!(parse_to_unicode(&colliding, 2).is_err());
        assert!(parse_to_unicode(b"begincmap usecmap endcmap", 2).is_err());
        Ok(())
    }

    #[test]
    fn unicode_text_respects_glyph_edges() -> Result<()> {
        let encoding = Rc::new(Encoding {
            width: 2,
            forward: HashMap::from([(10, "fi".into()), (12, "é".into()), (13, "😀".into())]),
            inverse: HashMap::from([('é', Some(12)), ('😀', Some(13)), ('x', None)]),
            embedded: true,
        });
        let mut segments = Vec::new();
        let mut budget = 100;
        let mut lexer = Lexer::new(b"<000a000c> <000d>");
        for _ in 0..2 {
            add_segment(lexer.cmap_token()?, &encoding, &mut segments, &mut budget)?;
        }
        assert_eq!(&segments[0].text, "fié");
        assert_eq!(segments[0].source_offset(2)?, 2);
        assert_eq!(segments[0].source_offset(4)?, 4);
        assert!(segments[0].source_offset(1).is_err());
        assert!(Pattern::new("é😀".as_bytes()).spans_segments(&segments, false));
        assert_eq!(encoding.encode("😀é")?, [0, 13, 0, 12]);
        assert!(encoding.encode("Ж").is_err());
        assert!(encoding.encode("x").is_err());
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

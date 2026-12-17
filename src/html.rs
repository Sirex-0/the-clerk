//! Offline text conversions. Poppler extracts the PDF text layer. In the other
//! direction an HTML5 parser feeds a small typesetter, never a browser: the
//! submitted markup cannot trigger script execution or file/network requests.

use anyhow::{bail, ensure, Context, Result};
use lopdf::{
    content::{Content, Operation},
    dictionary, Document, Object, Stream,
};
use scraper::{ElementRef, Html};
use std::{
    fs::File,
    io::{Read, Write},
    path::Path,
    process::Stdio,
};
use tempfile::NamedTempFile;

const MAX_HTML: u64 = 8 * 1024 * 1024;
const MAX_TEXT: u64 = 32 * 1024 * 1024;
const MAX_PAGES: usize = 4096;

/// Export the searchable text layer, retaining page order, blank pages and
/// line/column spacing. This does not OCR scans or recreate illustrations.
pub fn pdf_to_html(input: &Path, output: &Path) -> Result<()> {
    ensure!(input.is_file(), "Choose a PDF file");
    let mut file = destination(output)?;
    // An absolute path also prevents input names starting with '-' being
    // interpreted as switches. Read in a bounded pipe rather than Command::output.
    let mut child = crate::local_tools::command("pdftotext")
        .args(["-layout", "-enc", "UTF-8", "-eol", "unix"])
        .arg(std::path::absolute(input)?)
        .arg("-")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("Cannot run pdftotext. Install Poppler and add its bin folder to PATH")?;
    let extracted = read_text(child.stdout.take().context("Missing text pipe")?, MAX_TEXT);
    if extracted.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let text = extracted?;
    ensure!(
        status.success(),
        "Cannot extract PDF text. Check for damage or password protection"
    );
    let title = input.file_stem().unwrap_or_default().to_string_lossy();
    write_html(&mut file, &title, &text)?;
    publish(file, output)
}

/// Typeset UTF-8 HTML as reflowed text on A4. Preserves headings, list
/// markers, line breaks and preformatted text. Ignores styling and pictures.
/// PDF base fonts support Western European text, not arbitrary Unicode.
pub fn html_to_pdf(input: &Path, output: &Path) -> Result<()> {
    ensure!(input.is_file(), "Choose a UTF-8 HTML file");
    let mut file = destination(output)?;
    let source = read_text(File::open(input)?, MAX_HTML)?;
    let mut pdf = typeset(&parse(&source)?)?;
    pdf.save_to(&mut file)?;
    publish(file, output)
}

fn read_text(reader: impl Read, max: u64) -> Result<String> {
    let mut bytes = Vec::new();
    reader.take(max + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= max,
        "Text exceeds the {} MiB limit",
        max / (1024 * 1024)
    );
    String::from_utf8(bytes).context("Expected UTF-8 text")
}

fn destination(output: &Path) -> Result<NamedTempFile> {
    ensure!(
        !output.try_exists()?,
        "Output already exists: {}",
        output.display()
    );
    Ok(NamedTempFile::new_in(
        output.parent().unwrap_or(Path::new(".")),
    )?)
}

fn publish(mut file: NamedTempFile, output: &Path) -> Result<()> {
    file.flush()?;
    file.persist_noclobber(output)
        .context("Cannot save without overwriting an existing file")?;
    Ok(())
}

fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            '\n' | '\t' => escaped.push(ch),
            _ if ch.is_control() => continue,
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn write_html(mut out: impl Write, title: &str, text: &str) -> Result<()> {
    ensure!(
        !text.trim().is_empty(),
        "No searchable text found. Scans need OCR first"
    );
    writeln!(
        out,
        r#"<!doctype html>
<html lang="und">
<head>
<meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{}</title>"#,
        escape(title)
    )?;
    out.write_all(
        br#"<style>
body{margin:0;background:#f4f3ef;color:#222b36}
main{max-width:58rem;margin:auto;padding:1rem}
section{background:white;margin-block:1rem;padding:clamp(1rem,5vw,4rem);border:1px solid #dfdfdc}
section::before{content:attr(aria-label);font:600 .75rem system-ui;color:#545c67}
pre{white-space:pre-wrap;overflow-wrap:anywhere;font:1rem/1.55 ui-monospace,monospace}
@media print{body{background:white}main,section{max-width:none;padding:0;margin:0;border:none}
section+section{break-before:page}section::before{display:none}pre{font-size:9pt}}
</style>
</head>
<body>
<main>
"#,
    )?;
    for (i, page) in text.split_terminator('\u{c}').enumerate() {
        ensure!(i < MAX_PAGES, "Too many pages (limit: {MAX_PAGES})");
        // A leading empty span prevents the HTML parser dropping a first LF.
        writeln!(
            out,
            r#"<section data-clerk-page="{}" aria-label="Page {}"><pre dir="auto"><span></span>{}</pre></section>"#,
            i + 1,
            i + 1,
            escape(page.trim_end_matches('\n'))
        )?;
    }
    writeln!(out, "</main>\n</body>\n</html>")?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Style {
    Body,
    Heading(i32),
    Pre,
    PageBreak,
}

#[derive(Debug)]
struct Block {
    style: Style,
    text: String,
}

#[derive(Default)]
struct Flow {
    blocks: Vec<Block>,
    current: String,
    seen_page: bool,
}

impl Flow {
    fn flush(&mut self, style: Style) {
        let text = std::mem::take(&mut self.current);
        if text.trim().is_empty() {
            return;
        }
        let text = if style == Style::Pre {
            text.replace('\t', "    ")
        } else {
            text.split('\n')
                .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
                .collect::<Vec<_>>()
                .join("\n")
        };
        self.blocks.push(Block { style, text });
    }

    fn visit(&mut self, el: ElementRef<'_>, parent: Style, depth: usize) -> Result<()> {
        ensure!(depth <= 128, "HTML nesting exceeds 128 levels");
        let tag = el.value().name();
        if el.attr("hidden").is_some()
            || el.attr("aria-hidden") == Some("true")
            || matches!(
                tag,
                "head"
                    | "script"
                    | "style"
                    | "template"
                    | "noscript"
                    | "iframe"
                    | "object"
                    | "embed"
                    | "svg"
                    | "audio"
                    | "video"
                    | "canvas"
            )
        {
            return Ok(());
        }
        let style = match tag {
            "h1" => Style::Heading(22),
            "h2" => Style::Heading(17),
            "h3" | "h4" | "h5" | "h6" => Style::Heading(14),
            "pre" => Style::Pre,
            _ => parent,
        };
        let is_block = style != parent
            || matches!(
                tag,
                "address"
                    | "article"
                    | "aside"
                    | "blockquote"
                    | "caption"
                    | "dd"
                    | "div"
                    | "dt"
                    | "figcaption"
                    | "footer"
                    | "header"
                    | "hr"
                    | "li"
                    | "main"
                    | "nav"
                    | "ol"
                    | "p"
                    | "section"
                    | "table"
                    | "tr"
                    | "ul"
            );
        if is_block {
            self.flush(parent);
        }
        if tag == "section" && el.attr("data-clerk-page").is_some() {
            if self.seen_page {
                self.blocks.push(Block {
                    style: Style::PageBreak,
                    text: String::new(),
                });
            }
            self.seen_page = true;
        }
        if tag == "br" {
            self.current.push('\n');
        }
        if tag == "img" {
            self.current.push_str(el.attr("alt").unwrap_or_default());
        }

        let mut number = el
            .attr("start")
            .and_then(|n| n.parse::<i32>().ok())
            .unwrap_or(1);
        for child in el.children() {
            if let Some(text) = child.value().as_text() {
                if style == Style::Pre {
                    self.current.push_str(text);
                } else {
                    self.current.extend(
                        text.chars()
                            .map(|c| if c.is_whitespace() { ' ' } else { c }),
                    );
                }
            } else if let Some(node) = ElementRef::wrap(child) {
                match node.value().name() {
                    "li" if matches!(tag, "ul" | "ol") => {
                        self.flush(style);
                        let start = self.blocks.len();
                        self.visit(node, style, depth + 1)?;
                        if let Some(item) = self.blocks.get_mut(start) {
                            if tag == "ol" {
                                number = node
                                    .attr("value")
                                    .and_then(|n| n.parse().ok())
                                    .unwrap_or(number);
                                item.text.insert_str(0, &format!("{number}. "));
                                number = number.saturating_add(1);
                            } else {
                                item.text.insert_str(0, "• ");
                            }
                        }
                    }
                    _ => {
                        if matches!(node.value().name(), "td" | "th")
                            && !self.current.trim().is_empty()
                        {
                            self.current.push_str(" | ");
                        }
                        self.visit(node, style, depth + 1)?;
                    }
                }
            }
        }
        if is_block {
            self.flush(style);
        }
        Ok(())
    }
}

fn parse(source: &str) -> Result<Vec<Block>> {
    let document = Html::parse_document(source.trim_start_matches('\u{feff}'));
    let mut flow = Flow::default();
    flow.visit(document.root_element(), Style::Body, 0)?;
    flow.flush(Style::Body);
    ensure!(
        flow.blocks.iter().any(|block| !block.text.is_empty()),
        "No printable HTML text found"
    );
    Ok(flow.blocks)
}

// The PDF base fonts all have a WinAnsi variant. Reject missing glyphs with
// their code point rather than quietly dropping characters from a document.
fn win_ansi(line: &str) -> Result<Vec<u8>> {
    const SPECIAL: &str = "€\0‚ƒ„…†‡ˆ‰Š‹Œ\0Ž\0\0‘’“”•–—˜™š›œ\0žŸ";
    line.chars().map(|c| match c {
        ' '..='~' | '\u{a0}'..='ÿ' => Ok(c as u8),
        _ => {
            if let Some(index) = SPECIAL.chars().position(|ch| ch != '\0' && ch == c) {
                return Ok(128 + index as u8);
            }
            bail!("HTML text contains U+{:04X}, which the built-in PDF fonts cannot display. Use Print to PDF in a browser for this document.", c as u32);
        }
    }).collect()
}

// Slightly overestimate advances (thousandths of an em) for Helvetica and
// Helvetica-Bold. Preformatted content uses Courier's fixed 600-unit advance.
fn advance(byte: u8, pre: bool) -> i32 {
    if pre {
        return 600;
    }
    match byte {
        b' ' | b'.' | b',' | b'i' | b'l' | b'j' | b'\'' | b'/' | b'\\' => 278,
        b'!' | b'(' | b')' | b'-' | b':' | b';' | b'[' | b']' | b'I' | b't' | b'f' => 333,
        b'r' | b'{' | b'}' => 389,
        b'0'..=b'9' | b'a' | b'c' | b'e' | b'k' | b's' | b'v' | b'x' | b'y' | b'z' => 556,
        b'm' => 889,
        b'w' | b'G' | b'O' | b'Q' => 778,
        b'M' => 833,
        b'W' => 944,
        b'@' => 1015,
        b'A'..=b'Z' => 722,
        b'a'..=b'z' => 611,
        0x80..=0xff => 1000,
        b'%' => 889,
        _ => 722,
    }
}

const MARGIN: i32 = 54;
const WIDTH: i32 = 595;
const HEIGHT: i32 = 842;

// Always consume at least one byte, including for URLs or a long series of
// non-breaking characters. WinAnsi means boundaries are always single-byte.
fn wrap(line: &[u8], size: i32, pre: bool) -> (&[u8], &[u8]) {
    let mut width = 0;
    let mut space = None;
    for (idx, &byte) in line.iter().enumerate() {
        if byte == b' ' && !pre && idx > 0 {
            space = Some(idx);
        }
        width += advance(byte, pre) * size;
        if width > (WIDTH - 2 * MARGIN) * 1000 {
            if let Some(pos) = space {
                return (&line[..pos], &line[pos + 1..]);
            }
            return line.split_at(idx.max(1));
        }
    }
    (line, &[])
}

fn typeset(blocks: &[Block]) -> Result<Document> {
    let mut doc = Document::with_version("1.5");
    let pages = doc.new_object_id();
    let mut fonts = lopdf::Dictionary::new();
    for (key, name) in [
        ("Body", "Helvetica"),
        ("Heading", "Helvetica-Bold"),
        ("Code", "Courier"),
    ] {
        let font = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1",
            "BaseFont" => name, "Encoding" => "WinAnsiEncoding",
        });
        fonts.set(key, font);
    }
    let resources = doc.add_object(dictionary! { "Font" => fonts });
    let mut kids = Vec::<Object>::new();
    let mut ops = Vec::new();
    let mut finish_page = |ops: &mut Vec<Operation>| -> Result<()> {
        ensure!(
            kids.len() < MAX_PAGES,
            "Too many pages (limit: {MAX_PAGES})"
        );
        let bytes = Content {
            operations: std::mem::take(ops),
        }
        .encode()?;
        let content = doc.add_object(Stream::new(dictionary! {}, bytes));
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages, "Contents" => content,
        });
        kids.push(page.into());
        Ok(())
    };
    let mut y = HEIGHT - MARGIN;
    for block in blocks {
        let (font, size) = match block.style {
            Style::PageBreak => {
                finish_page(&mut ops)?;
                y = HEIGHT - MARGIN;
                continue;
            }
            Style::Body => ("Body", 11),
            Style::Heading(pt) => ("Heading", pt),
            Style::Pre => ("Code", 10),
        };
        let leading = size + 5;
        if matches!(block.style, Style::Heading(_)) && !ops.is_empty() {
            y -= 6;
            if y < MARGIN + leading + 16 {
                finish_page(&mut ops)?;
                y = HEIGHT - MARGIN;
            }
        }
        for line in block.text.split('\n') {
            let bytes = win_ansi(line)?;
            let mut rest = bytes.as_slice();
            loop {
                if y < MARGIN + leading {
                    finish_page(&mut ops)?;
                    y = HEIGHT - MARGIN;
                }
                let (run, tail) = wrap(rest, size, block.style == Style::Pre);
                if !run.is_empty() {
                    ops.extend([
                        Operation::new("BT", vec![]),
                        Operation::new("Tf", vec![font.into(), size.into()]),
                        Operation::new("Td", vec![MARGIN.into(), (y - size).into()]),
                        Operation::new(
                            "Tj",
                            vec![Object::String(
                                run.to_vec(),
                                lopdf::StringFormat::Hexadecimal,
                            )],
                        ),
                        Operation::new("ET", vec![]),
                    ]);
                }
                y -= leading;
                if tail.is_empty() {
                    break;
                }
                rest = tail;
            }
        }
        y -= 6;
    }
    finish_page(&mut ops)?;
    doc.objects.insert(pages, dictionary! {
        "Type" => "Pages", "Count" => kids.len() as i64, "Kids" => kids,
        "Resources" => resources, "MediaBox" => vec![0.into(), 0.into(), WIDTH.into(), HEIGHT.into()],
    }.into());
    let root = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
    doc.trailer.set("Root", root);
    doc.compress();
    Ok(doc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn html_is_inert_and_preserves_unicode_and_empty_pages() {
        let mut output = Vec::new();
        write_html(
            &mut output,
            "</title><link href='x'>",
            "Привет & \"你好\"\n\x0c\x0c\n</pre><script>bad()</script>\x0c",
        )
        .unwrap();
        let html = String::from_utf8(output).unwrap();
        assert_eq!(html.matches("<section ").count(), 3);
        assert!(html.contains("Привет &amp; &quot;你好&quot;"));
        assert!(html.contains("&lt;/title&gt;&lt;link href=&#39;x&#39;&gt;"));
        assert!(html.contains("&lt;/pre&gt;&lt;script&gt;bad()"));
        assert!(!html.contains("<script"));
        assert!(!html.contains("<link"));
        assert!(html.contains("default-src 'none'"));
        assert!(write_html(Vec::new(), "", " \x0c\n").is_err());
    }

    #[test]
    fn parser_keeps_visible_text_not_markup_or_resources() {
        let source = r#"<title>private</title><style>body{display:none}</style>
        <h1>Hello, <em>world</em>!</h1><p>A&nbsp; B &amp; C<br>New line</p>
        <script src="https://example.invalid">secret</script>
        <iframe src="file:///never">fallback</iframe><p hidden>private</p>
        <img src="file:///never" alt="Diagram"><ul><li>A</li><li>B</li></ul>
        <ol start="3"><li><p>C</p></li><li value="9">D</li></ol>
        <table><tr><th>Day</th><th>Temp</th></tr><tr><td>Mon</td><td>25</td></tr></table>
        <pre>if (x)\n  f();</pre>"#;
        let blocks = parse(source).unwrap();
        assert_eq!(blocks[0].style, Style::Heading(22));
        let text: Vec<_> = blocks.iter().map(|b| b.text.as_str()).collect();
        assert_eq!(
            text,
            [
                "Hello, world!",
                "A B & C\nNew line",
                "Diagram",
                "• A",
                "• B",
                "3. C",
                "9. D",
                "Day | Temp",
                "Mon | 25",
                "if (x)\\n  f();"
            ]
        );
        assert!(parse("<script>nope</script><div hidden>nothing</div>").is_err());
    }

    #[test]
    fn imported_pdf_pages_survive_a_text_round_trip() {
        let mut html = Vec::new();
        write_html(&mut html, "A", "A\x0c\x0cB\x0c").unwrap();
        let blocks = parse(std::str::from_utf8(&html).unwrap()).unwrap();
        let pdf = typeset(&blocks).unwrap();
        assert_eq!(pdf.get_pages().len(), 3);
        assert!(pdf.extract_text(&[1]).unwrap().contains('A'));
        assert!(pdf.extract_text(&[2]).unwrap().trim().is_empty());
        assert!(pdf.extract_text(&[3]).unwrap().contains('B'));
    }

    #[test]
    fn breaks_long_words_without_losing_content_and_paginates() {
        let mut line: &[u8] = &[b'W'; 300];
        let mut total = 0;
        while !line.is_empty() {
            let (run, rest) = wrap(line, 22, false);
            assert!(!run.is_empty());
            assert!(run.len() <= 23);
            total += run.len();
            line = rest;
        }
        assert_eq!(total, 300);
        let pdf = typeset(&parse(&"<p>Line of text</p>".repeat(100)).unwrap()).unwrap();
        assert!(pdf.get_pages().len() >= 3);
        assert_eq!(win_ansi("café • €").unwrap(), b"caf\xe9 \x95 \x80");
    }

    #[test]
    fn unsupported_text_and_existing_outputs_are_safe() {
        let tmp = tempfile::tempdir().unwrap();
        let input = tmp.path().join("sample.htm");
        let output = tmp.path().join("sample.pdf");
        fs::write(&input, "<p>你好</p>").unwrap();
        assert!(html_to_pdf(&input, &output)
            .unwrap_err()
            .to_string()
            .contains("U+4F60"));
        assert!(!output.exists());
        fs::write(&input, "<p>Valid</p>").unwrap();
        fs::write(&output, b"keep").unwrap();
        assert!(html_to_pdf(&input, &output).is_err());
        assert_eq!(fs::read(&output).unwrap(), b"keep");
        assert!(read_text("9999".as_bytes(), 3).is_err());
        assert!(read_text(&[0xff][..], 3).is_err());
    }

    #[test]
    fn poppler_can_extract_native_output() {
        if crate::local_tools::command("pdftotext").arg("-v").output().is_err() {
            return; // Optional integration check on machines with Poppler.
        }
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source.html");
        let pdf = tmp.path().join("-local file.pdf");
        let html = tmp.path().join("export.html");
        fs::write(
            &source,
            "<h1>Heading</h1><p>Café &amp; &lt;tag&gt; (a) \\ b</p>",
        )
        .unwrap();
        html_to_pdf(&source, &pdf).unwrap();
        pdf_to_html(&pdf, &html).unwrap();
        let text = fs::read_to_string(html).unwrap();
        assert!(text.contains("Heading"));
        assert!(text.contains("Café &amp; &lt;tag&gt; (a) \\ b"), "{text}");
    }
}

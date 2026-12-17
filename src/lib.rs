use std::io::{BufRead, IsTerminal, Read};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

pub mod advanced;
pub mod background;
pub mod batch;
pub mod compare;
pub mod edit;
pub mod html;
pub mod image_tools;
pub mod images;
pub mod local_tools;
pub mod ocr;
pub mod office;
pub mod optimize;
pub mod redact;
pub mod security;
pub mod text_edit;
pub mod thumbnails;
#[cfg(feature = "desktop")]
pub mod ui_font;
#[cfg(feature = "desktop")]
pub mod ui_theme;

#[cfg(feature = "windows-setup")]
pub mod windows_setup;

const HELP: &str = "The Clerk — local PDF tools
  optimize IN.pdf OUT.pdf
  pdf-to-jpg IN.pdf OUT_DIR [DPI]
  jpg-to-pdf OUT.pdf JPG...
  pdf-to-docx|pdf-to-pptx|pdf-to-xlsx IN.pdf OUT
  office-to-pdf IN OUT.pdf
  pdf-to-html IN.pdf OUT.html
  html-to-pdf IN.html OUT.pdf
  select-pages IN.pdf OUT.pdf 3,1,2
  rotate IN.pdf OUT.pdf DEGREES [PAGES]
  merge OUT.pdf PDF...
  crop IN.pdf OUT.pdf TOP RIGHT BOTTOM LEFT [PAGES]
  number-pages IN.pdf OUT.pdf [START] [PAGES]
  watermark IN.pdf OUT.pdf TEXT [PAGES]
  replace-text IN.pdf OUT.pdf FIND REPLACEMENT [PAGES]
  stamp-signature IN.pdf OUT.pdf NAME [PAGES]
  compare LEFT.pdf RIGHT.pdf REPORT.html
  redact IN.pdf OUT.pdf LEFT TOP WIDTH HEIGHT DPI [PAGES]
  protect IN.pdf OUT.pdf   (user password and owner password on two separate stdin lines)
  unlock IN.pdf OUT.pdf    (known password on stdin)
  resize-image IN OUT WIDTH HEIGHT [fit|stretch]
  convert-image IN OUT jpg|png|webp|bmp
  compress-image IN OUT MAX_KB [resize]
  remove-background IN OUT.png [TOLERANCE] [COLOR]
  ocr IN.pdf OUT.pdf [LANGUAGES] [DPI] [deskew]
  image-preset IN OUT photo50|image20";

pub fn run(args: &[String]) -> Result<()> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        [] | ["-h" | "--help" | "help"] => println!("{HELP}"),
        ["optimize", input, output] => optimize::optimize(Path::new(input), Path::new(output))?,
        ["pdf-to-jpg", input, directory] => {
            images::pdf_to_jpg(Path::new(input), Path::new(directory), 150)?;
        }
        ["pdf-to-jpg", input, directory, dpi] => {
            let dpi = dpi
                .parse::<u32>()
                .context("DPI must be a positive integer")?;
            images::pdf_to_jpg(Path::new(input), Path::new(directory), dpi)?;
        }
        ["jpg-to-pdf", output, files @ ..] if !files.is_empty() => {
            images::jpg_to_pdf(&paths(files), Path::new(output))?;
        }
        ["pdf-to-docx", input, output] => office::pdf_to_docx(Path::new(input), Path::new(output))?,
        ["pdf-to-pptx", input, output] => office::pdf_to_pptx(Path::new(input), Path::new(output))?,
        ["pdf-to-xlsx", input, output] => office::pdf_to_xlsx(Path::new(input), Path::new(output))?,
        ["office-to-pdf", input, output] => {
            office::office_to_pdf(Path::new(input), Path::new(output))?
        }
        ["pdf-to-html", input, output] => html::pdf_to_html(Path::new(input), Path::new(output))?,
        ["html-to-pdf", input, output] => html::html_to_pdf(Path::new(input), Path::new(output))?,
        ["select-pages", input, output, ordered] => {
            edit::select_pages(Path::new(input), Path::new(output), &parse_pages(ordered)?)?;
        }
        ["rotate", input, output, degrees] => {
            edit::rotate(
                Path::new(input),
                Path::new(output),
                degrees.parse().context("Invalid angle")?,
                &[],
            )?;
        }
        ["rotate", input, output, degrees, pages] => {
            edit::rotate(
                Path::new(input),
                Path::new(output),
                degrees.parse().context("Invalid angle")?,
                &parse_pages(pages)?,
            )?;
        }
        ["merge", output, files @ ..] if !files.is_empty() => {
            edit::merge(&paths(files), Path::new(output))?;
        }
        ["crop", input, output, top, right, bottom, left, pages @ ..] => {
            let margins = parse_rectangle([top, right, bottom, left])?;
            advanced::crop(
                Path::new(input),
                Path::new(output),
                margins,
                &optional_pages(pages)?,
            )
        }?,
        ["number-pages", input, output, rest @ ..] => {
            let (start, pages) = match rest {
                [] => (1, vec![]),
                [start, pages @ ..] => (
                    start
                        .parse::<u32>()
                        .context("Invalid starting page number")?,
                    optional_pages(pages)?,
                ),
            };
            advanced::page_numbers(Path::new(input), Path::new(output), start, &pages)?;
        }
        ["watermark", input, output, text, pages @ ..] => advanced::watermark(
            Path::new(input),
            Path::new(output),
            text,
            &optional_pages(pages)?,
        )?,
        ["replace-text", input, output, from, to, pages @ ..] => {
            let count = text_edit::replace_text(
                Path::new(input),
                Path::new(output),
                from,
                to,
                &optional_pages(pages)?,
            )?;
            println!("Replaced {count} matching text occurrence(s).");
        }
        ["stamp-signature", input, output, name, pages @ ..] => {
            let pages = if pages.is_empty() {
                vec![1]
            } else {
                optional_pages(pages)?
            };
            advanced::stamp_signature(Path::new(input), Path::new(output), name, &pages)?;
        }
        ["compare", left, right, output] => {
            compare::compare(Path::new(left), Path::new(right), Path::new(output))?
        }
        ["redact", input, output, left, top, width, height, dpi, pages @ ..] => {
            let rect = parse_rectangle([left, top, width, height])?;
            let dpi = dpi
                .parse::<u32>()
                .context("DPI must be a positive integer")?;
            redact::redact(
                Path::new(input),
                Path::new(output),
                &optional_pages(pages)?,
                rect,
                dpi,
            )?;
        }
        ["protect", input, output] => {
            let mut reader = password_stdin()?;
            let user = password_line(&mut reader)?;
            let owner = password_line(&mut reader)?;
            security::protect(Path::new(input), Path::new(output), &user, &owner)?;
        }
        ["unlock", input, output] => {
            let mut reader = password_stdin()?;
            let password = password_line(&mut reader)?;
            security::unlock(Path::new(input), Path::new(output), &password)?;
        }
        ["resize-image", input, output, width, height, chosen @ ..] => {
            let mode = match chosen {
                [] | ["fit"] => image_tools::ResizeMode::Fit,
                ["stretch"] => image_tools::ResizeMode::Stretch,
                _ => bail!("Resize mode must be fit or stretch"),
            };
            image_tools::resize(
                Path::new(input),
                Path::new(output),
                width.parse().context("Invalid width")?,
                height.parse().context("Invalid height")?,
                mode,
            )?;
        }
        ["convert-image", input, output, format] => image_tools::convert(
            Path::new(input),
            Path::new(output),
            image_tools::Format::from_name(format)?,
        )?,
        ["compress-image", input, output, kb, chosen @ ..] => {
            let allow_resize = match chosen {
                [] => false,
                ["resize"] => true,
                _ => bail!("Use resize to allow a smaller resolution"),
            };
            image_tools::compress(
                Path::new(input),
                Path::new(output),
                parse_kb(kb)?,
                allow_resize,
            )?;
        }
        ["remove-background", input, output, options @ ..] => {
            let (tolerance, color) = match options {
                [] => (background::DEFAULT_TOLERANCE, None),
                [tolerance] => (tolerance.parse().context("Invalid tolerance")?, None),
                [tolerance, color] => (
                    tolerance.parse().context("Invalid tolerance")?,
                    Some(background::parse_hex_color(color)?),
                ),
                _ => bail!("Expected a tolerance and optional #RRGGBB background color"),
            };
            background::remove_background(Path::new(input), Path::new(output), color, tolerance)?;
        }
        ["image-preset", input, output, preset] => {
            image_tools::compress_preset(
                Path::new(input),
                Path::new(output),
                image_tools::Preset::from_name(preset)?,
            )?;
        }
        ["ocr", input, output, extras @ ..] => {
            let mut options = ocr::OcrOptions::default();
            match extras {
                [] => {}
                [languages] => options.languages = (*languages).to_owned(),
                [languages, dpi] => {
                    options.languages = (*languages).to_owned();
                    options.dpi = dpi.parse().context("Invalid OCR DPI")?;
                }
                [languages, dpi, "deskew"] => {
                    options.languages = (*languages).to_owned();
                    options.dpi = dpi.parse().context("Invalid OCR DPI")?;
                    options.deskew = true;
                }
                _ => bail!("Expected OCR languages, DPI, then optional deskew"),
            }
            let report = ocr::searchable_pdf(Path::new(input), Path::new(output), &options)?;
            println!(
                "Pages: {} total, {} recognized, {} already searchable, {} without recognized text.",
                report.total_pages, report.recognized_pages, report.skipped_text_pages, report.empty_pages
            );
        }
        _ => bail!("Invalid command or arguments.\n{HELP}"),
    }
    Ok(())
}

fn parse_kb(value: &str) -> Result<u64> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if whole.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || fraction.len() > 3
        || !fraction.bytes().all(|b| b.is_ascii_digit())
        || value.ends_with('.')
    {
        bail!("Enter a positive KB limit (up to three decimal places)");
    }
    let whole: u64 = whole.parse().context("Invalid KB limit")?;
    let mut bytes = whole.checked_mul(1000).context("KB limit is too large")?;
    if !fraction.is_empty() {
        bytes = bytes
            .checked_add(fraction.parse::<u64>()? * 10_u64.pow(3 - fraction.len() as u32))
            .context("KB limit is too large")?;
    }
    if bytes == 0 {
        bail!("The KB limit must be at least one byte");
    }
    Ok(bytes)
}

fn optional_pages(words: &[&str]) -> Result<Vec<u32>> {
    match words {
        [] => Ok(Vec::new()),
        [pages] => parse_pages(pages),
        _ => bail!("Expected one comma-separated list of page numbers"),
    }
}

fn parse_rectangle(words: [&str; 4]) -> Result<[f64; 4]> {
    let mut values = [0.0; 4];
    for (out, text) in values.iter_mut().zip(words) {
        *out = text
            .parse::<f64>()
            .context("Expected a measurement in PDF points")?;
        if !out.is_finite() {
            bail!("Measurements must be finite");
        }
    }
    Ok(values)
}

fn password_stdin() -> Result<std::io::BufReader<std::io::StdinLock<'static>>> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        bail!("Use the desktop app for interactive password entry or pass passwords by redirected standard input. Never put a password in the command arguments.");
    }
    Ok(std::io::BufReader::new(stdin.lock()))
}

fn password_line(reader: &mut impl BufRead) -> Result<String> {
    let mut password = String::new();
    if reader.take(1024).read_line(&mut password)? == 0 || password.len() >= 1024 {
        bail!("Missing password or password too long");
    }
    if password.ends_with('\n') {
        password.pop();
        if password.ends_with('\r') {
            password.pop();
        }
    }
    Ok(password)
}

fn paths(words: &[&str]) -> Vec<PathBuf> {
    words.iter().map(PathBuf::from).collect()
}

/// Parse a comma-separated list of one-based PDF page numbers.
pub fn parse_pages(s: &str) -> Result<Vec<u32>> {
    s.split(',')
        .map(|s| {
            let number = s
                .trim()
                .parse::<u32>()
                .context("Use a comma-separated list of page numbers")?;
            if number == 0 {
                bail!("Page numbers start at 1");
            }
            Ok(number)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_decimal_kb_without_rounding_above_cap() {
        assert_eq!(parse_kb("4.125").unwrap(), 4125);
        assert_eq!(parse_kb("0.001").unwrap(), 1);
        assert_eq!(parse_kb("48").unwrap(), 48000);
        for invalid in [
            "0",
            "0.0001",
            "-1",
            "2.",
            ".2",
            "NaN",
            "18446744073709551615",
        ] {
            assert!(parse_kb(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn validates_page_list() {
        assert_eq!(parse_pages("3, 1,2").unwrap(), [3, 1, 2]);
        for bad in ["", "0", "1,", "-1"] {
            assert!(parse_pages(bad).is_err());
        }
    }
}

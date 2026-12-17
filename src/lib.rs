use std::io::{BufRead, IsTerminal, Read};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

pub mod advanced;
pub mod compare;
pub mod edit;
pub mod html;
pub mod images;
pub mod office;
pub mod optimize;
pub mod redact;
pub mod security;
pub mod text_edit;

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
  unlock IN.pdf OUT.pdf    (known password on stdin)";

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
        _ => bail!("Invalid command or arguments.\n{HELP}"),
    }
    Ok(())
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

fn parse_pages(s: &str) -> Result<Vec<u32>> {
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
    fn validates_page_list() {
        assert_eq!(parse_pages("3, 1,2").unwrap(), [3, 1, 2]);
        for bad in ["", "0", "1,", "-1"] {
            assert!(parse_pages(bad).is_err());
        }
    }
}

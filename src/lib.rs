use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

pub mod edit;
pub mod html;
pub mod images;
pub mod office;
pub mod optimize;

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
  merge OUT.pdf PDF...";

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
        _ => bail!("Invalid command or arguments.\n{HELP}"),
    }
    Ok(())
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

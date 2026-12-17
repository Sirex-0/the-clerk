//! Lossless PDF optimization. This does not render pages or resample images.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::{ensure, Context, Result};
use lopdf::{Document, Object, ObjectId};
use tempfile::NamedTempFile;

/// Write a new PDF, copying the input exactly if rewriting would not save space.
/// Never overwrite an existing file, including an alias of the source.
pub fn optimize(input: &Path, output: &Path) -> Result<()> {
    ensure!(
        !output.try_exists()?,
        "Output already exists: {}",
        output.display()
    );
    let original = fs::read(input).with_context(|| format!("Cannot read {}", input.display()))?;
    let bytes = optimize_bytes(original)?;
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut staged = NamedTempFile::new_in(parent).context("Cannot create temporary PDF")?;
    staged.write_all(&bytes)?;
    staged.as_file().sync_all()?;
    staged
        .persist_noclobber(output)
        .with_context(|| format!("Cannot save {}", output.display()))?;
    Ok(())
}

fn optimize_bytes(original: Vec<u8>) -> Result<Vec<u8>> {
    let mut doc = Document::load_mem(&original).context("Cannot read PDF")?;
    ensure!(
        !doc.trailer.has(b"Encrypt") && doc.encryption_state.is_none(),
        "Cannot optimize an encrypted PDF; use an unlocked copy"
    );
    let pages = doc.get_pages();
    ensure!(!pages.is_empty(), "PDF has no readable pages");

    // lopdf can skip individual objects that fail to parse. Check all live
    // references before pruning; never publish a partially loaded document.
    let live = live_objects(&doc)?;
    doc.objects.retain(|id, _| live.contains(id));
    doc.max_id = doc.objects.keys().next_back().context("Empty PDF")?.0;
    // lopdf's writer walks every object number up to max_id, including gaps.
    ensure!(
        doc.max_id <= 8_388_607,
        "PDF object number exceeds the supported range"
    );
    doc.trailer.remove(b"XRefStm"); // No longer valid after rewriting a hybrid file.

    // FlateDecode was introduced in PDF 1.2. Leave XMP metadata, font
    // programs, attachments and already encoded streams alone.
    if doc.version.as_str() >= "1.2" {
        let contents: HashSet<_> = pages
            .values()
            .flat_map(|id| doc.get_page_contents(*id))
            .collect();
        for (id, object) in &mut doc.objects {
            let Object::Stream(stream) = object else {
                continue;
            };
            let subtype = stream.dict.get(b"Subtype").and_then(Object::as_name);
            if (contents.contains(id) || matches!(subtype, Ok(b"Image" | b"Form")))
                && stream.allows_compression
                && !stream.dict.has(b"Filter")
                && !stream.dict.has(b"DecodeParms")
                && !stream.dict.has(b"F")
            {
                stream.compress().context("Cannot compress PDF stream")?;
            }
        }
    }

    let mut candidate = Vec::new();
    doc.save_to(&mut candidate)
        .context("Cannot write optimized PDF")?;
    if candidate.len() >= original.len() {
        return Ok(original);
    }
    drop(original);

    let check = Document::load_mem(&candidate).context("Cannot reopen optimized PDF")?;
    ensure!(
        check.get_pages() == pages,
        "Page order changed during optimization"
    );
    for (id, expected) in &doc.objects {
        let actual = check
            .objects
            .get(id)
            .context("Missing object in optimized PDF")?;
        if let Object::Stream(stream) = expected {
            ensure!(
                actual.as_stream()?.content == stream.content,
                "Stream mismatch in optimized PDF"
            );
        }
    }
    Ok(candidate)
}

/// Follow references iteratively: page trees and annotations can form cycles.
pub(crate) fn live_objects(doc: &Document) -> Result<HashSet<ObjectId>> {
    let mut ids = HashSet::new();
    let mut pending: Vec<_> = doc.trailer.iter().map(|(_, value)| value).collect();
    while let Some(object) = pending.pop() {
        match object {
            Object::Reference(id) if ids.insert(*id) => {
                pending.push(
                    doc.objects.get(id).with_context(|| {
                        format!("Missing referenced PDF object {} {}", id.0, id.1)
                    })?,
                );
            }
            Object::Array(items) => pending.extend(items),
            Object::Dictionary(dict) => {
                ensure!(
                    !dict.has_type(b"Sig")
                        && !dict.has_type(b"DocTimeStamp")
                        && !(dict.has(b"ByteRange") && dict.has(b"Contents")),
                    "Rewriting a signed PDF would invalidate its signature"
                );
                pending.extend(dict.iter().map(|(_, value)| value));
            }
            Object::Stream(stream) => {
                let length = stream.dict.get_deref(b"Length", doc)?.as_i64()?;
                ensure!(
                    length == stream.content.len() as i64,
                    "Incomplete PDF stream"
                );
                pending.extend(stream.dict.iter().map(|(_, value)| value));
            }
            _ => {}
        }
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::{dictionary, Stream};

    fn fixture(repeats: usize) -> Document {
        let mut doc = Document::with_version("1.5");
        let pages = doc.new_object_id();
        let contents = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 10 10 re f\n".repeat(repeats),
        ));
        let mut kids = Vec::new();
        for rotation in [0, 90] {
            let page = doc.add_object(dictionary! {
                "Type" => "Page", "Parent" => pages, "Contents" => contents,
                "Rotate" => rotation, "Resources" => dictionary! {},
                "MediaBox" => vec![0.into(), 0.into(), 200.into(), 300.into()],
            });
            kids.push(page.into());
        }
        doc.set_object(
            pages,
            dictionary! {"Type" => "Pages", "Kids" => kids, "Count" => 2},
        );
        let catalog = doc.add_object(dictionary! {"Type" => "Catalog", "Pages" => pages});
        doc.trailer.set("Root", catalog);
        doc
    }

    #[test]
    fn shrinks_shared_content_and_preserves_pages_and_metadata() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("input.pdf");
        let output = dir.path().join("output.pdf");
        let mut doc = fixture(1000);
        let orphan = doc.add_object(Object::string_literal("Unused"));
        let info = doc.add_object(dictionary! { "Title" => Object::string_literal("Example") });
        doc.trailer.set("Info", info);
        doc.save(&input)?;
        let before = fs::read(&input)?;
        optimize(&input, &output)?;
        assert_eq!(fs::read(input)?, before);
        assert!(fs::metadata(&output)?.len() < before.len() as u64 / 2);
        let result = Document::load(output)?;
        assert_eq!(result.get_pages(), doc.get_pages());
        assert_eq!(result.get_dictionary(info)?, doc.get_dictionary(info)?);
        assert!(!result.objects.contains_key(&orphan));
        for id in doc.page_iter() {
            assert_eq!(result.get_page_content(id)?, doc.get_page_content(id)?);
            assert_eq!(result.get_dictionary(id)?, doc.get_dictionary(id)?);
        }
        Ok(())
    }

    #[test]
    fn retains_identical_bytes_if_no_savings() -> Result<()> {
        let mut original = Vec::new();
        fixture(1).save_to(&mut original)?;
        assert_eq!(optimize_bytes(original.clone())?, original);
        Ok(())
    }

    #[test]
    fn never_clobbers_input_or_output() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("input.pdf");
        let output = dir.path().join("existing.pdf");
        fixture(200).save(&input)?;
        let before = fs::read(&input)?;
        fs::write(&output, b"untouched")?;
        assert!(optimize(&input, &input).is_err());
        assert!(optimize(&input, &output).is_err());
        assert_eq!(fs::read(input)?, before);
        assert_eq!(fs::read(output)?, b"untouched");
        Ok(())
    }

    #[test]
    fn rejects_signed_or_incomplete_inputs_without_writing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("input.pdf");
        let output = dir.path().join("output.pdf");
        fs::write(&input, b"not a PDF")?;
        assert!(optimize(&input, &output).is_err());
        let mut doc = fixture(500);
        doc.catalog_mut()?.set(
            "Perms",
            dictionary! {"DocMDP" => dictionary! {"Type" => "Sig"}},
        );
        doc.save(&input)?;
        assert!(optimize(&input, &output)
            .unwrap_err()
            .to_string()
            .contains("signed"));
        let mut doc = fixture(500);
        doc.trailer.set("Info", Object::Reference((999, 0)));
        doc.save(&input)?;
        assert!(optimize(&input, &output).is_err());
        assert!(!output.exists());
        Ok(())
    }
}

//! Page operations without rasterization. Selection and merge produce page-only PDFs:
//! document-level bookmarks, metadata, attachments and tagging are not copied.
//! This is **not** redaction: a retained page can still have hidden resources.

use std::{
    collections::{HashMap, HashSet},
    io::{BufWriter, Seek, Write},
    path::{Path, PathBuf},
};

use anyhow::{bail, ensure, Context, Result};
use lopdf::{dictionary, Dictionary, Document, Object, ObjectId};
use tempfile::NamedTempFile;

use crate::optimize::live_objects;

/// Keep these distinct, one-based page numbers in the requested order.
pub fn select_pages(input: &Path, output: &Path, pages: &[u32]) -> Result<()> {
    ensure!(!pages.is_empty(), "Select at least one page");
    assemble([input], output, pages)
}

/// Concatenate pages in file order, without rasterizing text or images.
pub fn merge(inputs: &[PathBuf], output: &Path) -> Result<()> {
    ensure!(inputs.len() >= 2, "Choose at least two PDFs to merge");
    assemble(inputs.iter().map(PathBuf::as_path), output, &[])
}

/// Rotate clockwise relative to each page's effective orientation. An empty
/// selection means all pages. Unlike extraction this retains the catalog.
pub fn rotate(input: &Path, output: &Path, degrees: i32, pages: &[u32]) -> Result<()> {
    ensure!(
        degrees % 90 == 0,
        "Rotation must be a multiple of 90 degrees"
    );
    let (mut doc, all) = open(input)?;
    for id in selection(&all, pages)? {
        let angle = match inherited(&doc, id, b"Rotate")? {
            Some(value) => doc.dereference(value)?.1.as_i64()?,
            None => 0,
        };
        ensure!(angle % 90 == 0, "PDF has an invalid page rotation");
        let new_angle = (angle.rem_euclid(360) + i64::from(degrees)).rem_euclid(360);
        doc.get_dictionary_mut(id)?.set("Rotate", new_angle);
    }
    save(doc, output, all.len())
}

pub(crate) fn open(path: &Path) -> Result<(Document, Vec<ObjectId>)> {
    let mut doc =
        Document::load(path).with_context(|| format!("Cannot read {}", path.display()))?;
    ensure!(
        !doc.trailer.has(b"Encrypt") && doc.encryption_state.is_none(),
        "Editing encrypted PDFs is not supported"
    );
    ensure!(
        !doc.catalog()?.has(b"Perms"),
        "Editing this PDF could invalidate a digital signature"
    );
    // Verify reachable references, streams and signatures before editing.
    let live = live_objects(&doc)?;
    doc.objects.retain(|id, _| live.contains(id));
    doc.max_id = doc.objects.keys().next_back().context("Empty PDF")?.0;
    doc.trailer.remove(b"XRefStm");
    let count = doc
        .catalog()?
        .get_deref(b"Pages", &doc)?
        .as_dict()?
        .get_deref(b"Count", &doc)?
        .as_i64()?;
    // Don't use an untrusted page count as a Vec capacity.
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    for id in doc.page_iter() {
        ensure!(seen.insert(id), "Duplicate page in the PDF page tree");
        ids.push(id);
    }
    ensure!(
        !ids.is_empty() && count == ids.len() as i64,
        "Empty or damaged PDF page tree"
    );
    Ok((doc, ids))
}

pub(crate) fn selection(all: &[ObjectId], pages: &[u32]) -> Result<Vec<ObjectId>> {
    if pages.is_empty() {
        return Ok(all.to_vec());
    }
    let mut seen = HashSet::new();
    pages
        .iter()
        .map(|&n| {
            ensure!(
                n > 0 && n as usize <= all.len(),
                "Page {n} is outside 1–{}",
                all.len()
            );
            ensure!(seen.insert(n), "Page {n} was selected more than once");
            Ok(all[n as usize - 1])
        })
        .collect()
}

/// Look up attributes on the closest ancestor before replacing /Parent.
pub(crate) fn inherited<'a>(
    doc: &'a Document,
    mut id: ObjectId,
    key: &[u8],
) -> Result<Option<&'a Object>> {
    for _ in 0..=256 {
        let node = doc.get_dictionary(id)?;
        if let Ok(value) = node.get(key) {
            if !matches!(value, Object::Null) {
                return Ok(Some(value));
            }
        }
        match node.get(b"Parent") {
            Ok(parent) => id = parent.as_reference()?,
            Err(_) => return Ok(None),
        }
    }
    bail!("Cyclic or excessively deep PDF page tree")
}

fn assemble<'a>(
    inputs: impl IntoIterator<Item = &'a Path>,
    output: &Path,
    pages: &[u32],
) -> Result<()> {
    let mut dest = Document::with_version("1.7");
    let parent = dest.new_object_id();
    let mut kids = Vec::new();
    for input in inputs {
        let (mut source, all) = open(input)?;
        let catalog = source.catalog()?;
        ensure!(
            !catalog.has(b"AcroForm") && !catalog.has(b"OCProperties"),
            "Cannot safely extract or merge PDFs with interactive forms or layers"
        );
        if source.version > dest.version {
            dest.version.clone_from(&source.version);
        }

        let selected = selection(&all, pages)?;
        let mut importer = Importer::new(&mut dest);
        // Reserve all page IDs first, including targets of forward links.
        for &id in &selected {
            let new_id = importer.dest.new_object_id();
            importer.ids.insert(id, new_id);
            kids.push(Object::Reference(new_id));
        }
        for id in selected {
            let mut page = source.get_dictionary(id)?.clone();
            page.remove(b"Parent");
            page.remove(b"StructParents");
            for key in ["Resources", "MediaBox", "CropBox", "Rotate"] {
                if let Some(value) = inherited(&source, id, key.as_bytes())? {
                    page.set(key, value.clone());
                }
            }
            ensure!(page.has(b"MediaBox"), "Page has no media box");
            importer.relink_dict(&mut page, 0)?;
            page.set("Parent", parent);
            importer.dest.set_object(importer.ids[&id], page);
        }
        importer.copy_dependencies(&mut source)?;
    }
    let count = kids.len();
    dest.set_object(
        parent,
        dictionary! { "Type" => "Pages", "Kids" => kids, "Count" => count as i64 },
    );
    let catalog = dest.add_object(dictionary! { "Type" => "Catalog", "Pages" => parent });
    dest.trailer.set("Root", catalog);
    save(dest, output, count)
}

/// Import only the graph reachable from retained pages. A separate ID map for
/// each input avoids collisions and preserves shared resources and backlinks.
struct Importer<'a> {
    dest: &'a mut Document,
    ids: HashMap<ObjectId, ObjectId>,
    pending: Vec<ObjectId>,
}

impl<'a> Importer<'a> {
    fn new(dest: &'a mut Document) -> Self {
        Self {
            dest,
            ids: HashMap::new(),
            pending: Vec::new(),
        }
    }

    fn copy_dependencies(&mut self, source: &mut Document) -> Result<()> {
        while let Some(id) = self.pending.pop() {
            let mut object = source
                .objects
                .remove(&id)
                .context("Broken PDF object reference")?;
            ensure!(
                !matches!(object.type_name(), Ok(b"Page" | b"Pages" | b"Catalog")),
                "A retained page links to a removed page or the original document"
            );
            self.relink(&mut object, 0)?;
            self.dest.set_object(self.ids[&id], object);
        }
        Ok(())
    }

    fn relink(&mut self, object: &mut Object, depth: usize) -> Result<()> {
        ensure!(depth <= 128, "Excessively nested PDF object");
        match object {
            Object::Reference(id) => {
                *id = *self.ids.entry(*id).or_insert_with(|| {
                    self.pending.push(*id);
                    self.dest.new_object_id()
                });
            }
            Object::Array(items) => {
                for item in items {
                    self.relink(item, depth + 1)?;
                }
            }
            Object::Dictionary(dict) => self.relink_dict(dict, depth)?,
            Object::Stream(stream) => self.relink_dict(&mut stream.dict, depth)?,
            _ => {}
        }
        Ok(())
    }

    fn relink_dict(&mut self, dict: &mut Dictionary, depth: usize) -> Result<()> {
        ensure!(
            dict.get(b"Subtype").and_then(Object::as_name).ok() != Some(b"Widget"),
            "Cannot safely copy interactive form widgets"
        );
        let destination = if dict.get(b"S").and_then(Object::as_name).ok() == Some(b"GoTo") {
            dict.get(b"D")
        } else {
            dict.get(b"Dest")
        };
        ensure!(
            !matches!(destination, Ok(Object::Name(_) | Object::String(..))),
            "Cannot safely copy a link to a named PDF destination"
        );
        for (_, value) in dict.iter_mut() {
            self.relink(value, depth + 1)?;
        }
        Ok(())
    }
}

pub(crate) fn save(mut doc: Document, output: &Path, expected: usize) -> Result<()> {
    ensure!(
        !output.try_exists()?,
        "Output already exists: {}",
        output.display()
    );
    // lopdf's writer visits every object number, even in sparse files.
    ensure!(
        doc.max_id <= 8_388_607,
        "PDF object number exceeds the supported range"
    );
    let dir = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut tmp = NamedTempFile::new_in(dir)?;
    {
        let mut writer = BufWriter::new(tmp.as_file_mut());
        doc.save_to(&mut writer)?;
        writer.flush()?;
    }
    drop(doc);
    tmp.as_file().sync_all()?;
    tmp.as_file_mut().rewind()?;
    let check = Document::load_from(tmp.as_file_mut()).context("Failed to reopen edited PDF")?;
    live_objects(&check).context("Edited PDF failed integrity check")?;
    ensure!(
        check.page_iter().count() == expected,
        "Edited PDF failed page count check"
    );
    tmp.persist_noclobber(output)
        .with_context(|| format!("Cannot create {} (choose a new file)", output.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::Stream;
    use std::fs;
    use tempfile::tempdir;

    // Three pages, deliberately different tree and object-ID orders, with
    // inherited font resources and boxes at different depths in the tree.
    fn sample(prefix: &str) -> Document {
        let mut doc = Document::with_version("1.7");
        let root = doc.new_object_id();
        let branch = doc.new_object_id();
        let font = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica"
        });
        let resources = doc.add_object(dictionary! { "Font" => dictionary! { "F" => font } });
        let mut kids = Vec::new();
        for i in (1..=3).rev() {
            let text = format!("BT /F 12 Tf 40 50 Td ({prefix}{i}) Tj ET");
            let stream = doc.add_object(Stream::new(dictionary! {}, text.into_bytes()));
            let id = doc.add_object(dictionary! {
                "Type" => "Page", "Parent" => branch, "Contents" => stream
            });
            if i == 2 {
                doc.get_dictionary_mut(id).unwrap().set("Rotate", 0);
            }
            kids.push(Object::Reference(id));
        }
        kids.reverse();
        doc.set_object(
            branch,
            dictionary! {
                "Type" => "Pages", "Count" => 3, "Parent" => root, "Kids" => kids,
                "CropBox" => vec![2.into(), 3.into(), 220.into(), 340.into()], "Rotate" => 90
            },
        );
        doc.set_object(
            root,
            dictionary! {
                "Type" => "Pages", "Count" => 3, "Kids" => vec![Object::Reference(branch)],
                "MediaBox" => vec![0.into(), 0.into(), 240.into(), 360.into()],
                "Resources" => resources
            },
        );
        let catalog = doc.add_object(dictionary! {
            "Type" => "Catalog", "Pages" => root, "Lang" => Object::string_literal("en")
        });
        doc.trailer.set("Root", catalog);
        doc
    }

    fn page_text(doc: &Document) -> Vec<String> {
        doc.page_iter()
            .map(|id| {
                let content = String::from_utf8(doc.get_page_content(id).unwrap()).unwrap();
                content
                    .split_once('(')
                    .unwrap()
                    .1
                    .split_once(')')
                    .unwrap()
                    .0
                    .to_owned()
            })
            .collect()
    }

    #[test]
    fn selects_in_order_and_preserves_inheritance_without_omitted_content() -> Result<()> {
        let dir = tempdir()?;
        let input = dir.path().join("input.pdf");
        let output = dir.path().join("output.pdf");
        sample("Page").save(&input)?;
        let before = fs::read(&input)?;
        select_pages(&input, &output, &[3, 1])?;
        assert_eq!(fs::read(&input)?, before);
        let (doc, ids) = open(&output)?;
        assert_eq!(page_text(&doc), ["Page3", "Page1"]);
        assert!(!fs::read(output)?.windows(5).any(|w| w == b"Page2"));
        let first = doc.get_dictionary(ids[0])?;
        assert_eq!(first.get(b"Rotate")?.as_i64()?, 90);
        assert_eq!(first.get(b"CropBox")?.as_array()?[0].as_i64()?, 2);
        assert_eq!(first.get(b"MediaBox")?.as_array()?[3].as_i64()?, 360);
        let shared = first.get(b"Resources")?.as_reference()?;
        assert_eq!(
            doc.get_dictionary(ids[1])?
                .get(b"Resources")?
                .as_reference()?,
            shared
        );
        let fonts = doc.get_dictionary(shared)?.get(b"Font")?.as_dict()?;
        assert!(fonts.get_deref(b"F", &doc)?.as_dict()?.has_type(b"Font"));
        Ok(())
    }

    #[test]
    fn rotates_relative_to_inherited_or_explicit_angle_and_retains_catalog() -> Result<()> {
        let dir = tempdir()?;
        let input = dir.path().join("input.pdf");
        let partial = dir.path().join("partial.pdf");
        let all = dir.path().join("all.pdf");
        sample("A").save(&input)?;
        rotate(&input, &partial, -90, &[1, 2])?;
        let (doc, ids) = open(&partial)?;
        assert_eq!(doc.get_dictionary(ids[0])?.get(b"Rotate")?.as_i64()?, 0);
        assert_eq!(doc.get_dictionary(ids[1])?.get(b"Rotate")?.as_i64()?, 270);
        assert!(!doc.get_dictionary(ids[2])?.has(b"Rotate"));
        rotate(&partial, &all, 450, &[])?;
        let (doc, ids) = open(&all)?;
        assert!(doc.catalog()?.has(b"Lang"));
        assert_eq!(
            ids.iter()
                .map(|id| doc
                    .get_dictionary(*id)
                    .unwrap()
                    .get(b"Rotate")
                    .unwrap()
                    .as_i64()
                    .unwrap())
                .collect::<Vec<_>>(),
            [90, 0, 180]
        );
        Ok(())
    }

    #[test]
    fn merges_colliding_ids_and_relinks_annotations_between_retained_pages() -> Result<()> {
        let dir = tempdir()?;
        let a = dir.path().join("a.pdf");
        let b = dir.path().join("b.pdf");
        let out = dir.path().join("merged.pdf");
        sample("A").save(&a)?;
        let mut source = sample("B");
        let ids = source.get_pages();
        let link = source.add_object(dictionary! {
            "Type" => "Annot", "Subtype" => "Link", "P" => ids[&1],
            "Rect" => vec![0.into(), 0.into(), 40.into(), 20.into()],
            "Dest" => vec![Object::Reference(ids[&3]), "Fit".into()]
        });
        source
            .get_dictionary_mut(ids[&1])?
            .set("Annots", vec![Object::Reference(link)]);
        source.save(&b)?;
        // Don't drag a removed page back into the file via its annotation.
        assert!(select_pages(&b, &out, &[1]).is_err());
        assert!(!out.exists());
        merge(&[a, b], &out)?;
        let (doc, pages) = open(&out)?;
        assert_eq!(page_text(&doc), ["A1", "A2", "A3", "B1", "B2", "B3"]);
        let annots = doc.get_dictionary(pages[3])?.get(b"Annots")?.as_array()?;
        let link = doc.get_dictionary(annots[0].as_reference()?)?;
        assert_eq!(link.get(b"P")?.as_reference()?, pages[3]);
        assert_eq!(link.get(b"Dest")?.as_array()?[0].as_reference()?, pages[5]);
        Ok(())
    }

    #[test]
    fn invalid_edits_and_existing_paths_never_write_or_replace() -> Result<()> {
        let dir = tempdir()?;
        let input = dir.path().join("input.pdf");
        let output = dir.path().join("output.pdf");
        sample("X").save(&input)?;
        let before = fs::read(&input)?;
        for pages in [&[][..], &[0], &[4], &[1, 1]] {
            assert!(select_pages(&input, &output, pages).is_err());
        }
        assert!(rotate(&input, &output, 45, &[]).is_err());
        assert!(merge(std::slice::from_ref(&input), &output).is_err());
        assert!(!output.exists());
        assert!(rotate(&input, &input, 90, &[]).is_err());
        fs::write(&output, b"existing output")?;
        assert!(select_pages(&input, &output, &[1]).is_err());
        assert_eq!(fs::read(input)?, before);
        assert_eq!(fs::read(output)?, b"existing output");
        Ok(())
    }

    #[test]
    fn rejects_signatures_and_unsafe_page_only_imports() -> Result<()> {
        let dir = tempdir()?;
        let input = dir.path().join("input.pdf");
        let output = dir.path().join("output.pdf");
        for key in ["AcroForm", "OCProperties"] {
            let mut doc = sample("F");
            doc.catalog_mut()?.set(key, dictionary! {});
            doc.save(&input)?;
            assert!(select_pages(&input, &output, &[1]).is_err());
        }
        let mut doc = sample("S");
        let signature = doc.add_object(dictionary! { "Type" => "Sig" });
        doc.catalog_mut()?.set("AcroForm", dictionary! {
            "Fields" => vec![Object::Dictionary(dictionary! { "FT" => "Sig", "V" => signature })]
        });
        doc.save(&input)?;
        assert!(rotate(&input, &output, 90, &[]).is_err());
        assert!(!output.exists());
        Ok(())
    }
}

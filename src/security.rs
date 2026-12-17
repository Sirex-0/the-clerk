//! Password security for PDFs you are authorized to change. Rewriting keeps
//! the current document, not its prior revisions, and refuses signed PDFs.

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::Path;
use std::sync::Arc;

use anyhow::{anyhow, ensure, Context, Result};
use lopdf_sec::encryption::{
    crypt_filters::{Aes256CryptFilter, CryptFilter},
    PasswordAlgorithm,
};
use lopdf_sec::xref::XrefType;
use lopdf_sec::{
    Dictionary, Document, EncryptionState, EncryptionVersion, LoadOptions, Object, ObjectId,
    Permissions,
};
use tempfile::NamedTempFile;

const MAX_FILE: u64 = 128 * 1024 * 1024;
const MAX_OBJECT_ID: u32 = 8_388_607;
const MAX_STREAM: usize = 64 * 1024 * 1024;
const STANDARD_FILTER: &[u8] = b"StdCF";

/// Add PDF 2.0 AES-256 (revision 6) password protection. Passwords must be
/// distinguishable after normalization; both can open the document.
pub fn protect(
    input: &Path,
    output: &Path,
    user_password: &str,
    owner_password: &str,
) -> Result<()> {
    for password in [user_password, owner_password] {
        ensure!(
            !password.trim().is_empty() && !password.chars().any(char::is_control),
            "Passwords must not be empty or contain control characters"
        );
        ensure!(
            password.len() <= 127,
            "New PDF passwords must be at most 127 UTF-8 bytes"
        );
    }
    let mut staged = stage(output)?;
    let mut document = read_document(input, None)?;
    ensure!(
        !document.trailer.has(b"Encrypt") && !document.was_encrypted(),
        "This PDF is already encrypted. Unlock it first"
    );
    prepare_rewrite(&mut document)?;

    let mut key = [0_u8; 32];
    let mut identifier = [0_u8; 16];
    getrandom::fill(&mut key)
        .map_err(|_| anyhow!("Could not obtain a secure random encryption key"))?;
    getrandom::fill(&mut identifier)
        .map_err(|_| anyhow!("Could not obtain a secure random PDF identifier"))?;
    ensure_file_id(&mut document, identifier);
    document.version = "2.0".to_string();
    document.catalog_mut()?.remove(b"Version");

    let filter: Arc<dyn CryptFilter> = Arc::new(Aes256CryptFilter);
    let state = EncryptionState::try_from(EncryptionVersion::V5 {
        encrypt_metadata: true,
        crypt_filters: BTreeMap::from([(STANDARD_FILTER.to_vec(), filter)]),
        file_encryption_key: &key,
        stream_filter: STANDARD_FILTER.to_vec(),
        string_filter: STANDARD_FILTER.to_vec(),
        owner_password,
        user_password,
        permissions: Permissions::all(),
    })
    .map_err(|_| anyhow!("Cannot use these passwords for PDF encryption"))?;
    document
        .encrypt(&state)
        .map_err(|_| anyhow!("Could not encrypt every PDF object"))?;
    let algorithm = PasswordAlgorithm::try_from(&document)?;
    let sanitize = |password| {
        algorithm
            .sanitize_password(password)
            .map_err(|_| anyhow!("Cannot use these passwords for PDF encryption"))
    };
    let user = sanitize(user_password)?;
    let owner = sanitize(owner_password)?;
    ensure!(
        !user.is_empty() && !owner.is_empty() && user.len() <= 127 && owner.len() <= 127,
        "Normalized passwords must be nonempty and at most 127 UTF-8 bytes"
    );
    ensure!(user != owner, "Use different user and owner passwords");

    // Ensure a nonempty open password really is required by the written file.
    let expected_pages = document.get_pages();
    write_pdf(&mut document, &mut staged)?;
    drop(document);
    let locked = read_document(staged.path(), None)?;
    let encryption = locked
        .get_encrypted()
        .context("Output PDF is not password-protected")?;
    ensure!(
        encryption.get(b"R")?.as_i64()? == 6 && encryption.get(b"V")?.as_i64()? == 5,
        "Output PDF does not use AES-256 revision 6"
    );
    drop(locked);
    let opened = read_document(staged.path(), Some(user_password))?;
    ensure!(
        opened.was_encrypted() && validate_document(&opened)?.0 == expected_pages,
        "Could not verify the protected PDF"
    );
    publish(staged, output)
}

/// Remove PDF encryption with a known password, never by recovery or guessing.
/// If the PDF has owner restrictions, only the authenticated owner can unlock it.
pub fn unlock(input: &Path, output: &Path, password: &str) -> Result<()> {
    ensure!(!password.is_empty(), "Enter the known PDF password");
    ensure!(password.len() <= 4096, "Password is too long");
    let mut staged = stage(output)?;
    let mut document = read_document(input, Some(password))?;
    require_known_password(&document, password)?;
    let expected_pages = prepare_rewrite(&mut document)?;
    document.encryption_state = None;
    write_pdf(&mut document, &mut staged)?;
    drop(document);
    let check = read_document(staged.path(), None)?;
    ensure!(
        !check.trailer.has(b"Encrypt")
            && !check.was_encrypted()
            && validate_document(&check)?.0 == expected_pages,
        "Could not verify the unlocked PDF"
    );
    publish(staged, output)
}

fn require_known_password(doc: &Document, password: &str) -> Result<()> {
    let state = doc
        .encryption_state
        .as_ref()
        .context("The PDF is not encrypted or its encryption is unsupported")?;
    ensure!(!doc.trailer.has(b"Encrypt"), "The PDF was not decrypted");

    // Some PDFs have an empty user password and open without prompting. The
    // loader can open them automatically. Still require the supplied credential
    // to match, using the original password hashes and file identifier.
    let mut authentication = Document::new();
    if let Ok(id) = doc.trailer.get(b"ID") {
        authentication.trailer.set("ID", id.clone());
    }
    let encrypted = authentication.add_object(state.encode()?);
    authentication.trailer.set("Encrypt", encrypted);
    let expected = Permissions::all() - Permissions::COPYABLE_FOR_ACCESSIBILITY;
    if state.permissions().contains(expected) {
        authentication
            .authenticate_password(password)
            .map_err(|_| anyhow!("Incorrect PDF password"))?;
    } else {
        authentication
            .authenticate_owner_password(password)
            .map_err(|_| anyhow!("This PDF requires its owner password to remove restrictions"))?;
    }
    if state.version() >= 4 {
        for name in [state.default_stream_filter(), state.default_string_filter()] {
            ensure!(
                name.is_empty() || name == b"Identity" || state.crypt_filters().contains_key(name),
                "This PDF uses an unsupported encryption filter"
            );
        }
    }
    Ok(())
}

fn read_document(path: &Path, password: Option<&str>) -> Result<Document> {
    let input = File::open(path).with_context(|| format!("Cannot read {}", path.display()))?;
    let meta = input.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= MAX_FILE,
        "Choose a PDF file no larger than 128 MiB"
    );
    let mut bytes = Vec::new();
    input.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_FILE,
        "Choose a PDF file no larger than 128 MiB"
    );
    let options = LoadOptions {
        password: password.map(str::to_owned),
        strict: true,
        max_decompressed_size: Some(MAX_STREAM),
        ..LoadOptions::default()
    };
    // Some parser error variants include arbitrary dictionary names from the
    // input. Never expose an upstream diagnostic from a password operation.
    let document =
        Document::load_mem_with_options(&bytes, options).map_err(|error| match error {
            lopdf_sec::Error::InvalidPassword => {
                anyhow!("Incorrect PDF password or unsupported encryption")
            }
            _ => anyhow!(
                "Cannot read a complete PDF. It may be damaged or use unsupported encryption"
            ),
        })?;
    if password.is_some() && document.was_encrypted() {
        verify_encrypted_payloads(&document, &bytes)?;
    }
    Ok(document)
}

/// The newer loader exposes the password API but can leave a ciphertext
/// payload in place after a padding error, even in strict mode. Re-read live
/// objects as raw ciphertext through the original lopdf parser and compare
/// the library's checked crypto result with the object about to be saved.
fn verify_encrypted_payloads(doc: &Document, bytes: &[u8]) -> Result<()> {
    use lopdf_sec::xref::XrefEntry;

    let (_, live) = validate_document(doc)?;
    let state = doc
        .encryption_state
        .as_ref()
        .context("Missing encryption state")?;
    let mut baseline = lopdf::Document::new();
    for (&id, entry) in &doc.reference_table.entries {
        if let &XrefEntry::Normal { offset, generation } = entry {
            baseline
                .reference_table
                .insert(id, lopdf::xref::XrefEntry::Normal { offset, generation });
        }
    }
    let start = bytes
        .windows(5)
        .position(|seq| seq == b"%PDF-")
        .unwrap_or(0);
    let raw = lopdf::Reader {
        buffer: &bytes[start..],
        document: baseline,
        encryption_state: None,
        raw_objects: BTreeMap::new(),
    };
    let error = || {
        anyhow!("Cannot verify all encrypted PDF objects. The file may be damaged or use unsupported filters")
    };
    let get_raw = |id| raw.get_object(id, &mut HashSet::new()).map_err(|_| error());
    let encryption = get_raw(state.encrypt_object_id().ok_or_else(error)?)?;
    if let Ok(filter) = encryption.as_dict().map_err(|_| error())?.get(b"EFF") {
        ensure!(
            filter.as_name().map_err(|_| error())? == state.default_stream_filter(),
            "Separate encryption filters for PDF attachments are not supported"
        );
    }
    let mut objects = HashSet::new();
    for id in live {
        match doc.reference_table.get(id.0) {
            Some(XrefEntry::Compressed { container, .. }) => {
                objects.insert((*container, 0));
            }
            Some(XrefEntry::Normal { .. }) => {
                objects.insert(id);
            }
            _ => return Err(error()),
        }
    }
    for id in objects {
        let loaded = doc.objects.get(&id).ok_or_else(error)?;
        verify_payload(state, id, &get_raw(id)?, loaded).map_err(|_| error())?;
    }
    Ok(())
}

fn verify_payload(
    state: &EncryptionState,
    id: ObjectId,
    raw: &lopdf::Object,
    plain: &Object,
) -> Result<()> {
    let wrong = || anyhow!("Encrypted payload mismatch");
    let verify_bytes =
        |filter: Arc<dyn CryptFilter>, encrypted: &[u8], expected: &[u8]| -> Result<()> {
            let key = filter.compute_key(state.file_encryption_key(), id)?;
            ensure!(
                filter.decrypt(&key, encrypted)? == expected,
                "Encrypted payload mismatch"
            );
            Ok(())
        };
    let verify_dict = |original: &lopdf::Dictionary, decoded: &Dictionary| -> Result<()> {
        for (key, raw_value) in original.iter() {
            // The loaded stream length now describes the plaintext. Other
            // fields are checked recursively if encryption applies to them.
            if key != b"Length" {
                verify_payload(state, id, raw_value, decoded.get(key)?)?;
            }
        }
        Ok(())
    };
    match raw {
        lopdf::Object::String(encrypted, _) => {
            verify_bytes(state.get_string_filter(), encrypted, plain.as_str()?)
        }
        lopdf::Object::Array(original) => {
            let decoded = plain.as_array()?;
            ensure!(original.len() == decoded.len(), "Encrypted array mismatch");
            for (raw_value, value) in original.iter().zip(decoded) {
                verify_payload(state, id, raw_value, value)?;
            }
            Ok(())
        }
        lopdf::Object::Dictionary(original) => verify_dict(original, plain.as_dict()?),
        lopdf::Object::Stream(original) => {
            let decoded = plain.as_stream()?;
            if original.dict.has_type(b"XRef")
                || (original.dict.has_type(b"Metadata") && !state.encrypt_metadata())
            {
                ensure!(
                    original.content == decoded.content,
                    "Unencrypted stream mismatch"
                );
                return Ok(());
            }
            if original
                .filters()
                .is_ok_and(|filters| filters.contains(&b"Crypt".as_slice()))
            {
                return Err(wrong());
            }
            verify_dict(&original.dict, &decoded.dict)?;
            verify_bytes(
                state.get_stream_filter(),
                &original.content,
                &decoded.content,
            )
        }
        _ => Ok(()),
    }
}

fn ensure_file_id(doc: &mut Document, generated: [u8; 16]) {
    let mut permanent = Object::String(generated.to_vec(), lopdf_sec::StringFormat::Hexadecimal);
    if let Ok(id) = doc.trailer.get(b"ID").and_then(Object::as_array) {
        if let Some(first @ Object::String(bytes, _)) = id.first() {
            if !bytes.is_empty() {
                permanent = first.clone();
            }
        }
    }
    doc.trailer.set(
        "ID",
        vec![
            permanent,
            Object::String(generated.to_vec(), lopdf_sec::StringFormat::Hexadecimal),
        ],
    );
}

fn prepare_rewrite(doc: &mut Document) -> Result<BTreeMap<u32, ObjectId>> {
    // Old incremental and hybrid xref pointers don't describe the new file.
    if doc.trailer.has_type(b"XRef") {
        for key in [
            b"Type".as_slice(),
            b"Length",
            b"Filter",
            b"DecodeParms",
            b"W",
            b"Index",
        ] {
            doc.trailer.remove(key);
        }
    }
    for key in [b"Prev".as_slice(), b"XRefStm"] {
        doc.trailer.remove(key);
    }
    doc.reference_table.cross_reference_type = XrefType::CrossReferenceTable;

    let (pages, live) = validate_document(doc)?;
    doc.objects.retain(|id, _| live.contains(id));
    doc.max_id = doc.objects.keys().next_back().context("Empty PDF")?.0;
    ensure!(
        doc.max_id <= MAX_OBJECT_ID,
        "PDF object number exceeds the supported range"
    );
    Ok(pages)
}

fn validate_document(doc: &Document) -> Result<(BTreeMap<u32, ObjectId>, HashSet<ObjectId>)> {
    let catalog = doc.catalog().context("Missing PDF catalog")?;
    ensure!(
        !catalog.has(b"Perms"),
        "Rewriting a signed PDF would invalidate its signature"
    );
    let mut live = HashSet::new();
    let mut pending: Vec<_> = doc.trailer.iter().map(|(_, obj)| obj).collect();
    while let Some(obj) = pending.pop() {
        match obj {
            Object::Reference(id) if live.insert(*id) => {
                pending.push(doc.objects.get(id).context("Incomplete PDF object graph")?);
            }
            Object::Array(items) => pending.extend(items),
            Object::Dictionary(dict) => {
                validate_dictionary(dict)?;
                pending.extend(dict.iter().map(|(_, obj)| obj));
            }
            Object::Stream(stream) => {
                validate_dictionary(&stream.dict)?;
                ensure!(
                    stream.dict.get_deref(b"Length", doc)?.as_i64()? == stream.content.len() as i64,
                    "Incomplete PDF stream"
                );
                ensure!(
                    !stream.dict.has(b"F"),
                    "PDFs with external stream files are not supported"
                );
                ensure!(
                    !stream
                        .filters()
                        .is_ok_and(|filters| filters.contains(&b"Crypt".as_slice())),
                    "PDFs with custom stream encryption filters are not supported"
                );
                pending.extend(stream.dict.iter().map(|(_, obj)| obj));
            }
            _ => {}
        }
    }
    let pages = doc.get_pages();
    let metric = catalog
        .get_deref(b"Pages", doc)?
        .as_dict()?
        .get_deref(b"Count", doc)?
        .as_i64()?;
    ensure!(
        !pages.is_empty()
            && pages.len() as i64 == metric
            && pages.values().copied().collect::<HashSet<_>>().len() == pages.len(),
        "Incomplete or damaged PDF page tree"
    );
    Ok((pages, live))
}

fn validate_dictionary(dict: &Dictionary) -> Result<()> {
    ensure!(
        !dict.has_type(b"Sig")
            && !dict.has_type(b"DocTimeStamp")
            && !(dict.has(b"ByteRange") && dict.has(b"Contents")),
        "Rewriting a signed PDF would invalidate its signature"
    );
    Ok(())
}

fn stage(output: &Path) -> Result<NamedTempFile> {
    ensure!(
        !output.try_exists()?,
        "Output already exists: {}",
        output.display()
    );
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    NamedTempFile::new_in(parent).context("Cannot create a temporary PDF in the output folder")
}

fn write_pdf(doc: &mut Document, file: &mut NamedTempFile) -> Result<()> {
    let mut writer = BufWriter::new(file);
    doc.save_to(&mut writer).context("Cannot write the PDF")?;
    writer.flush()?;
    Ok(())
}

fn publish(file: NamedTempFile, output: &Path) -> Result<()> {
    file.as_file().sync_all()?;
    file.persist_noclobber(output).with_context(|| {
        format!(
            "Cannot publish {} without overwriting an existing file",
            output.display()
        )
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf_sec::{dictionary, Stream, StringFormat};
    use std::{fs, process::Command};

    const OPEN: &str = "fixture-open!36";
    const OWNER: &str = "fixture-owner!47";
    const TITLE: &str = "Fixture confidential metadata";
    const STREAM_NOTE: &str = "Fixture confidential stream dictionary";
    const MESSAGE: &str = "Clerk security fixture";

    fn sample() -> (Document, ObjectId, ObjectId, ObjectId) {
        let mut doc = Document::with_version("1.7");
        let pages = doc.new_object_id();
        let font = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica",
        });
        let image = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject", "Subtype" => "Image", "Width" => 2, "Height" => 2,
                "BitsPerComponent" => 8, "ColorSpace" => "DeviceRGB",
                "PrivateNote" => Object::string_literal(STREAM_NOTE),
            },
            vec![235, 40, 65, 30, 160, 68, 0, 80, 212, 245, 220, 30],
        ));
        let contents = doc.add_object(Stream::new(
            dictionary! {},
            format!("BT /F1 14 Tf 20 60 Td ({MESSAGE}) Tj ET\nq 20 0 0 20 20 20 cm /Im1 Do Q\n")
                .into_bytes(),
        ));
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages, "Contents" => contents,
            "MediaBox" => vec![0.into(), 0.into(), 300.into(), 200.into()],
            "Resources" => dictionary! {
                "Font" => dictionary! { "F1" => font },
                "XObject" => dictionary! { "Im1" => image },
            },
        });
        doc.set_object(
            pages,
            dictionary! { "Type" => "Pages", "Count" => 1, "Kids" => vec![page.into()] },
        );
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
        let info = doc.add_object(dictionary! { "Title" => Object::string_literal(TITLE) });
        doc.trailer.set("Root", catalog);
        doc.trailer.set("Info", info);
        (doc, contents, image, info)
    }

    #[test]
    fn aes256_protect_and_unlock_preserve_content_stream_dictionary_and_metadata() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("original.pdf");
        let protected = dir.path().join("protected.pdf");
        let decrypted = dir.path().join("unlocked.pdf");
        let (mut source, content, img, info) = sample();
        source.save(&input)?;
        let original = fs::read(&input)?;
        protect(&input, &protected, OPEN, OWNER)?;
        assert_eq!(fs::read(&input)?, original);
        let encrypted = fs::read(&protected)?;
        for private in [TITLE, STREAM_NOTE, MESSAGE] {
            assert!(!encrypted
                .windows(private.len())
                .any(|part| part == private.as_bytes()));
        }
        assert!(!read_document(&protected, None)?.was_encrypted());
        assert!(read_document(&protected, None)?.is_encrypted());
        assert!(unlock(&protected, &decrypted, "wrong-fixture").is_err());
        assert!(!decrypted.exists());
        unlock(&protected, &decrypted, OPEN)?;
        let plain = read_document(&decrypted, None)?;
        assert!(!plain.is_encrypted());
        assert!(!plain.was_encrypted());
        assert_eq!(plain.get_pages(), source.get_pages());
        for id in [content, img] {
            let expected = source.get_object(id)?.as_stream()?;
            let actual = plain.get_object(id)?.as_stream()?;
            assert_eq!(actual.content, expected.content);
            assert_eq!(actual.dict, expected.dict);
        }
        assert_eq!(plain.get_dictionary(info)?, source.get_dictionary(info)?);
        let with_owner = dir.path().join("unlocked-with-owner.pdf");
        unlock(&protected, &with_owner, OWNER)?;
        assert!(with_owner.exists());
        Ok(())
    }

    #[test]
    fn prevents_overwrites_and_invalid_inputs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("original.pdf");
        let output = dir.path().join("output.pdf");
        let (mut source, ..) = sample();
        source.save(&input)?;
        let original = fs::read(&input)?;
        assert!(protect(&input, &input, OPEN, OWNER).is_err());
        assert_eq!(fs::read(&input)?, original);
        for (a, b) in [
            ("", OWNER),
            (" ", OWNER),
            (OPEN, OPEN),
            ("Hi \n fi", OWNER),
            ("\u{00ad}", OWNER),
            ("Ａ", "A"),
        ] {
            assert!(protect(&input, &output, a, b).is_err());
            assert!(!output.exists());
        }
        assert!(unlock(&input, &output, OPEN).is_err());
        let signature = source.add_object(dictionary! {
            "Type" => "Sig",
            "ByteRange" => vec![0.into(), 10.into(), 20.into(), 30.into()],
            "Contents" => Object::String(vec![0; 32], StringFormat::Hexadecimal),
        });
        source
            .catalog_mut()?
            .set("Perms", dictionary! { "DocMDP" => signature });
        let signed = dir.path().join("signed.pdf");
        source.save(&signed)?;
        assert!(protect(&signed, &output, OPEN, OWNER)
            .unwrap_err()
            .to_string()
            .contains("signed"));
        fs::write(&input, b"not a document")?;
        assert!(protect(&input, &output, OPEN, OWNER).is_err());
        assert!(!output.exists());
        Ok(())
    }

    #[test]
    fn refuses_a_damaged_ciphertext_stream_without_publishing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let plain = dir.path().join("sample.pdf");
        let protected = dir.path().join("protected.pdf");
        let corrupted = dir.path().join("damaged.pdf");
        let unlocked = dir.path().join("no-output.pdf");
        sample().0.save(&plain)?;
        protect(&plain, &protected, OPEN, OWNER)?;
        let mut bytes = fs::read(&protected)?;
        let data = bytes
            .windows(7)
            .position(|part| part == b"stream\n")
            .context("Expected stream")?
            + 7;
        let end = data
            + bytes[data..]
                .windows(10)
                .position(|part| part == b"\nendstream")
                .context("Expected stream end")?;
        ensure!(end >= data + 32, "Expected ciphertext and its IV");
        // Alter the previous block's final byte so the corresponding padding
        // byte in the final plaintext block is necessarily out of range.
        bytes[end - 17] ^= 0x80;
        fs::write(&corrupted, bytes)?;
        assert!(unlock(&corrupted, &unlocked, OPEN).is_err());
        assert!(!unlocked.exists());
        Ok(())
    }

    #[test]
    fn requires_real_owner_password_for_restricted_pdf_even_if_it_opens_without_password(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("owner-restricted.pdf");
        let output = dir.path().join("output.pdf");
        let (mut doc, ..) = sample();
        let filter: Arc<dyn CryptFilter> = Arc::new(Aes256CryptFilter);
        let state = EncryptionState::try_from(EncryptionVersion::V5 {
            encrypt_metadata: true,
            crypt_filters: BTreeMap::from([(STANDARD_FILTER.to_vec(), filter)]),
            file_encryption_key: &[121; 32],
            stream_filter: STANDARD_FILTER.to_vec(),
            string_filter: STANDARD_FILTER.to_vec(),
            owner_password: OWNER,
            user_password: "",
            permissions: Permissions::PRINTABLE,
        })?;
        doc.encrypt(&state)?;
        doc.save(&input)?;
        assert!(unlock(&input, &output, "incorrect")
            .unwrap_err()
            .to_string()
            .contains("owner password"));
        assert!(unlock(&input, &output, "").is_err());
        assert!(!output.exists());
        unlock(&input, &output, OWNER)?;
        assert!(output.exists());
        Ok(())
    }

    #[test]
    fn poppler_interoperability_when_installed() -> Result<()> {
        for command in ["pdftotext", "pdftoppm", "pdfinfo"] {
            if Command::new(command).arg("-v").output().is_err() {
                return Ok(());
            }
        }
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("original.pdf");
        let protected = dir.path().join("protected.pdf");
        let unlocked = dir.path().join("unlocked.pdf");
        sample().0.save(&input)?;
        protect(&input, &protected, OPEN, OWNER)?;
        let check_text = |password: Option<&str>, path: &Path| {
            let mut tool = Command::new("pdftotext");
            if let Some(password) = password {
                tool.args(["-upw", password]);
            }
            tool.arg(path).arg("-").output()
        };
        assert!(!check_text(None, &protected)?.status.success());
        let text = check_text(Some(OPEN), &protected)?;
        assert!(text.status.success());
        assert!(String::from_utf8(text.stdout)?.contains(MESSAGE));
        let info = Command::new("pdfinfo")
            .args(["-opw", OWNER])
            .arg(&protected)
            .output()?;
        assert!(info.status.success());
        let info = String::from_utf8(info.stdout)?;
        assert!(info.contains(TITLE));
        assert!(info.contains("AES-256"));
        unlock(&protected, &unlocked, OPEN)?;
        let text = check_text(None, &unlocked)?;
        assert!(text.status.success());
        assert!(String::from_utf8(text.stdout)?.contains(MESSAGE));
        let render = |path: &Path| -> Result<Vec<u8>> {
            let pixels = Command::new("pdftoppm")
                .args(["-r", "72", "-singlefile"])
                .arg(path)
                .output()?;
            assert!(pixels.status.success() && !pixels.stdout.is_empty());
            Ok(pixels.stdout)
        };
        assert_eq!(render(&input)?, render(&unlocked)?);
        Ok(())
    }
}

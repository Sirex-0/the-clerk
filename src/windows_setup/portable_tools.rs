//! Extract and verify an optional, hash-pinned helper distribution inside the
//! per-version staging directory. No system directories or PATH are touched.

use std::{
    collections::HashSet,
    fs,
    io::{Read, Seek},
    path::{Path, PathBuf},
};

use anyhow::{ensure, Context, Result};
use zip::{CompressionMethod, ZipArchive};

use super::bundle::{check_directory, hash_reader, make_child_dir, open_regular};
#[cfg(any(test, feature = "windows-setup-embedded"))]
use {super::bundle::transfer_and_hash, std::fs::OpenOptions};

pub(super) const ARCHIVE: &str = "Local tools.zip";
pub(super) const MAX_PACKED: u64 = 192 * 1024 * 1024;
const MAX_EXPANDED: u64 = 448 * 1024 * 1024;
const MAX_FILE: u64 = 128 * 1024 * 1024;
const REQUIRED: &[&str] = &[
    "bin/pdfinfo.exe",
    "bin/pdftoppm.exe",
    "bin/pdftotext.exe",
    "bin/tesseract.exe",
    "tessdata/eng.traineddata",
    "tessdata/pdf.ttf",
    "licenses/source-notices.txt",
];

pub(super) enum Destination<'a> {
    #[cfg(any(test, feature = "windows-setup-embedded"))]
    VerifyOnly,
    #[cfg(any(test, feature = "windows-setup-embedded"))]
    Install(&'a Path),
    VerifyInstall(&'a Path),
}

/// Recognize only safe, portable archive member names and the tool bundle's
/// expected directory structure. Names are checked using Windows rules, even
/// in tests running on other systems.
fn accepted_path(raw: &[u8]) -> Result<(&str, String)> {
    let name = std::str::from_utf8(raw).context("Invalid tool bundle filename")?;
    ensure!(
        name.len() <= 220
            && name
                .bytes()
                .all(|byte| { byte.is_ascii_alphanumeric() || b"/._- +()".contains(&byte) }),
        "Unsafe tool bundle filename"
    );
    let parts: Vec<_> = name.split('/').collect();
    ensure!(
        (2..=12).contains(&parts.len()) && parts.iter().all(|part| component_safe(part)),
        "Unsafe path in tool bundle"
    );
    let lower = name.to_ascii_lowercase();
    let leaf = lower.rsplit('/').next().unwrap_or_default();
    match parts[0] {
        "bin" => ensure!(
            parts.len() == 2 && (leaf.ends_with(".exe") || leaf.ends_with(".dll")),
            "Unexpected file in tool bin folder"
        ),
        "tessdata" => ensure!(
            parts.len() == 2 && (leaf.ends_with(".traineddata") || leaf == "pdf.ttf"),
            "Unexpected OCR language data file"
        ),
        "share" => ensure!(
            parts.len() >= 3 && parts[1] == "poppler",
            "Unexpected tool data directory"
        ),
        "licenses" => {}
        _ => anyhow::bail!("Unexpected directory in the tool bundle"),
    }
    Ok((name, lower))
}

fn component_safe(part: &str) -> bool {
    if part.is_empty() || part.len() > 128 || part.ends_with(['.', ' ']) || part.starts_with(' ') {
        return false;
    }
    let device = part
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    !matches!(device.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !(device.len() == 4
            && (device.starts_with("COM") || device.starts_with("LPT"))
            && device.as_bytes()[3].is_ascii_digit())
}

pub(super) fn process(reader: impl Read + Seek, destination: Destination<'_>) -> Result<()> {
    let mut zip = ZipArchive::new(reader).context("Invalid local tools ZIP")?;
    ensure!(
        (1..=4096).contains(&zip.len()),
        "Tool bundle file count outside limits"
    );
    match destination {
        #[cfg(any(test, feature = "windows-setup-embedded"))]
        Destination::Install(root) => make_child_dir(root)?,
        Destination::VerifyInstall(root) => check_directory(root)?,
        #[cfg(any(test, feature = "windows-setup-embedded"))]
        Destination::VerifyOnly => {}
    }
    let mut files = HashSet::new();
    let mut paths = std::collections::HashMap::new();
    let mut bytes = 0_u64;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        ensure!(
            entry.is_file()
                && !entry.is_symlink()
                && !entry.encrypted()
                && matches!(
                    entry.compression(),
                    CompressionMethod::Stored | CompressionMethod::Deflated
                )
                && (1..=MAX_FILE).contains(&entry.size()),
            "Invalid local tools archive member"
        );
        let (original, lower) = accepted_path(entry.name_raw())?;
        let original = original.to_owned();
        ensure!(files.insert(lower), "Duplicate path in the tool bundle");
        bytes = bytes
            .checked_add(entry.size())
            .context("Tool bundle is too large")?;
        ensure!(
            bytes <= MAX_EXPANDED,
            "Tool bundle exceeds its expanded size limit"
        );
        // Disallow differently-cased directory spellings and file/directory
        // collisions, even if a Linux test filesystem allows them.
        let split: Vec<_> = original.split('/').collect();
        let mut relative = String::new();
        for (index, component) in split.iter().enumerate() {
            if !relative.is_empty() {
                relative.push('/');
            }
            relative.push_str(component);
            let file = index + 1 == split.len();
            let key = relative.to_ascii_lowercase();
            let value = (relative.clone(), file);
            if let Some(existing) = paths.insert(key, value.clone()) {
                ensure!(existing == value, "Conflicting local tool paths");
            }
        }
        let size = entry.size();
        match destination {
            #[cfg(any(test, feature = "windows-setup-embedded"))]
            Destination::VerifyOnly => {
                let _ = hash_reader(&mut entry, size)?;
            }
            #[cfg(any(test, feature = "windows-setup-embedded"))]
            Destination::Install(root) => {
                let destination = entry_path(root, &split, true)?;
                let mut output = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(destination)?;
                transfer_and_hash(&mut entry, &mut output, size)?;
                output.sync_all()?;
            }
            Destination::VerifyInstall(root) => {
                let destination = entry_path(root, &split, false)?;
                let mut installed = open_regular(&destination)?;
                ensure!(
                    installed.metadata()?.len() == size
                        && hash_reader(&mut installed, size)? == hash_reader(&mut entry, size)?,
                    "An installed tool doesn't match its bundled copy: {original}"
                );
            }
        }
    }
    ensure!(
        REQUIRED.iter().all(|name| files.contains(*name)),
        "The local tools bundle is missing required OCR files"
    );
    let installed_root = match destination {
        Destination::VerifyInstall(root) => Some(root),
        #[cfg(any(test, feature = "windows-setup-embedded"))]
        Destination::VerifyOnly | Destination::Install(_) => None,
    };
    if let Some(root) = installed_root {
        // A new DLL beside a trusted helper must not be silently accepted when
        // Setup is run again. Size/entry limit bounds the verification walk.
        let mut pending = vec![root.to_path_buf()];
        let mut encountered = 0;
        while let Some(dir) = pending.pop() {
            for item in fs::read_dir(dir)? {
                let path = item?.path();
                let metadata = fs::symlink_metadata(&path)?;
                let relative = path
                    .strip_prefix(root)?
                    .to_str()
                    .context("Invalid installed tool filename")?
                    .replace('\\', "/");
                let expected = paths
                    .get(&relative.to_ascii_lowercase())
                    .context("Unexpected file in the installed tools")?;
                ensure!(
                    expected.1 != metadata.is_dir(),
                    "Installed tool type changed"
                );
                if metadata.is_dir() {
                    check_directory(&path)?;
                    pending.push(path);
                }
                encountered += 1;
                ensure!(
                    encountered <= paths.len(),
                    "Unexpected installed tools layout"
                );
            }
        }
        ensure!(encountered == paths.len(), "Incomplete installed tools");
    }
    Ok(())
}

fn entry_path(root: &Path, parts: &[&str], create: bool) -> Result<PathBuf> {
    let mut target = root.to_path_buf();
    for part in &parts[..parts.len() - 1] {
        target.push(part);
        if create {
            make_child_dir(&target)?;
        } else {
            check_directory(&target)?;
        }
    }
    target.push(parts[parts.len() - 1]);
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[test]
    fn windows_unsafe_archive_names_are_never_paths() {
        for name in [
            "bin/../foo.exe",
            "bin/COM1.exe",
            "bin/aux.dll",
            "bin/x.dll ",
            "bin/x.dll:alt",
            "C:/bin/x.exe",
            "bin\\x.dll",
            "/bin/x.dll",
            "tessdata/x.exe",
            "share/other/data",
            "bin/new/sub.exe",
        ] {
            assert!(accepted_path(name.as_bytes()).is_err(), "{name}");
        }
        assert_eq!(
            accepted_path(b"bin/pdfinfo.exe").unwrap().1,
            "bin/pdfinfo.exe"
        );
        assert!(accepted_path(b"share/poppler/cMap/Adobe-Japan1/Map").is_ok());
    }

    fn zip(extra: Option<&str>) -> Result<Vec<u8>> {
        use std::io::Write;
        let mut archive = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        for name in REQUIRED.iter().copied().chain(extra) {
            archive.start_file(name, zip::write::SimpleFileOptions::default())?;
            archive.write_all(name.as_bytes())?;
        }
        Ok(archive.finish()?.into_inner())
    }

    #[test]
    #[ignore = "requires the actual signed Windows runtime archive"]
    fn audit_release_tools_archive() -> Result<()> {
        let path = std::env::var_os("CLERK_AUDIT_TOOLS_ZIP")
            .context("Set CLERK_AUDIT_TOOLS_ZIP to the verified runtime archive")?;
        let current = PathBuf::from(path);
        process(open_regular(&current)?, Destination::VerifyOnly)?;
        let folder = tempfile::tempdir()?;
        let tools = folder.path().join("tools");
        process(open_regular(&current)?, Destination::Install(&tools))?;
        process(open_regular(&current)?, Destination::VerifyInstall(&tools))?;
        Ok(())
    }

    #[test]
    fn stages_and_verifies_exact_tools_and_refuses_unexpected_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let output = dir.path().join("tools");
        let bytes = zip(Some("bin/runtime.dll"))?;
        process(io::Cursor::new(&bytes), Destination::VerifyOnly)?;
        assert!(!output.exists());
        process(io::Cursor::new(&bytes), Destination::Install(&output))?;
        process(io::Cursor::new(&bytes), Destination::VerifyInstall(&output))?;
        fs::write(output.join("bin/extra.dll"), "not from the installer")?;
        assert!(process(io::Cursor::new(&bytes), Destination::VerifyInstall(&output)).is_err());
        let duplicate = zip(Some("bin/PDFINFO.EXE"))?;
        assert!(process(io::Cursor::new(&duplicate), Destination::VerifyOnly).is_err());
        Ok(())
    }
}

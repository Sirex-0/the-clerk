//! Per-user Windows setup engine for embedded or companion payloads.
//! The packaged setup executable pins both payload hashes at build time;
//! setup never looks online for an installer or requests elevation.

use std::path::PathBuf;

#[cfg(not(windows))]
use std::path::Path;

#[cfg(not(windows))]
use anyhow::Result;

#[derive(Clone, Copy, Debug, Default)]
pub struct SetupOptions {
    pub start_menu_shortcut: bool,
    pub launch: bool,
}

#[derive(Clone, Debug)]
pub struct SetupReport {
    /// Per-user application root, not the version-specific directory.
    pub install_dir: PathBuf,
    pub gui_path: PathBuf,
    pub cli_path: PathBuf,
    pub shortcut_created: bool,
    pub launched: bool,
    /// Optional actions can fail independently of installing verified files.
    pub warnings: Vec<String>,
}

#[cfg(not(windows))]
pub fn default_install_dir() -> Result<PathBuf> {
    anyhow::bail!("The Clerk Setup is only available for Windows")
}

#[cfg(not(windows))]
pub fn install(_options: &SetupOptions) -> Result<SetupReport> {
    anyhow::bail!("The Clerk Setup is only available for Windows")
}

#[cfg(not(windows))]
pub fn custom_install_dir(_parent: &Path) -> Result<PathBuf> {
    anyhow::bail!("The Clerk Setup is only available for Windows")
}

#[cfg(not(windows))]
pub fn install_at(_options: &SetupOptions, _parent: &Path) -> Result<SetupReport> {
    anyhow::bail!("The Clerk Setup is only available for Windows")
}

#[cfg(not(windows))]
pub fn verify_bundle() -> Result<()> {
    anyhow::bail!("The Clerk Setup is only available for Windows")
}

#[cfg(windows)]
pub use platform::{custom_install_dir, default_install_dir, install, install_at, verify_bundle};

#[cfg(any(windows, test))]
mod portable_tools;

#[cfg(any(windows, test))]
mod bundle {
    use std::fs::{self, File, Metadata, OpenOptions};
    use std::io::{self, ErrorKind, Read, Seek, Write};
    use std::path::{Path, PathBuf};

    use anyhow::{ensure, Context, Result};
    use sha2::{Digest, Sha256};

    use super::portable_tools;

    pub(super) const GUI: &str = "the-clerk-gui.exe";
    pub(super) const CLI: &str = "the-clerk.exe";
    pub(super) const INSTALL_NAME: &str = "The Clerk";
    const NOTICES: &str = "Third-party notices.zip";
    const MAX_NOTICES: u64 = 128 * 1024 * 1024;
    const MAX_EXE: u64 = 512 * 1024 * 1024;
    const MAX_PE_OFFSET: u64 = 1024 * 1024;
    pub(super) type Hash = [u8; 32];

    #[derive(Clone, Copy)]
    pub(super) struct Expected {
        pub gui: Hash,
        pub cli: Hash,
        pub notices: Option<Hash>,
        pub tools: Option<Hash>,
        pub machine: u16,
    }

    pub(super) fn parse_hash(value: &str) -> Result<Hash> {
        let mut hash = [0; 32];
        ensure!(
            value.len() == 64 && value.as_bytes().iter().all(u8::is_ascii_hexdigit),
            "Expected a SHA-256 digest with 64 hexadecimal digits"
        );
        for (i, byte) in hash.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&value[i * 2..i * 2 + 2], 16)?;
        }
        Ok(hash)
    }

    pub(super) fn format_hash(bytes: &[u8]) -> String {
        use std::fmt::Write;
        let mut out = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            write!(&mut out, "{b:02x}").expect("writing to String cannot fail");
        }
        out
    }

    fn release_name(expected: Expected) -> String {
        let mut sha = Sha256::new();
        sha.update(b"The Clerk Windows setup release\0");
        sha.update(expected.gui);
        sha.update(expected.cli);
        sha.update(expected.machine.to_le_bytes());
        if let Some(notices) = expected.notices {
            sha.update(notices);
        }
        if let Some(tools) = expected.tools {
            sha.update(b"\0Local tools\0");
            sha.update(tools);
        }
        format!("app-{}", format_hash(&sha.finalize()[..16]))
    }

    pub(super) fn metadata_if_present(path: &Path) -> Result<Option<Metadata>> {
        match fs::symlink_metadata(path) {
            Ok(meta) => Ok(Some(meta)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("Cannot inspect {}", path.display())),
        }
    }

    #[cfg(windows)]
    fn is_reparse(meta: &Metadata) -> bool {
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        meta.file_type().is_symlink()
            || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
    }

    #[cfg(not(windows))]
    fn is_reparse(meta: &Metadata) -> bool {
        meta.file_type().is_symlink()
    }

    pub(super) fn check_directory(path: &Path) -> Result<()> {
        let metadata = fs::symlink_metadata(path)
            .with_context(|| format!("Missing directory: {}", path.display()))?;
        check_directory_metadata(path, &metadata)
    }

    pub(super) fn check_directory_metadata(path: &Path, metadata: &Metadata) -> Result<()> {
        ensure!(
            metadata.is_dir() && !is_reparse(metadata),
            "Expected an ordinary local directory, not a link: {}",
            path.display()
        );
        Ok(())
    }

    pub(super) fn custom_child(parent: &Path) -> Result<PathBuf> {
        check_directory(parent)?;
        let child = parent.join(INSTALL_NAME);
        if let Some(metadata) = metadata_if_present(&child)? {
            check_directory_metadata(&child, &metadata)?;
        }
        Ok(child)
    }

    pub(super) fn make_child_dir(path: &Path) -> Result<()> {
        if metadata_if_present(path)?.is_none() {
            match fs::create_dir(path) {
                Ok(()) => (),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => (),
                Err(error) => {
                    return Err(error).with_context(|| format!("Cannot create {}", path.display()))
                }
            }
        }
        check_directory(path)
    }

    pub(super) fn open_regular(path: &Path) -> Result<File> {
        let meta = fs::symlink_metadata(path)
            .with_context(|| format!("Missing file: {}", path.display()))?;
        ensure!(
            meta.is_file() && !is_reparse(&meta),
            "Not a regular local file: {}",
            path.display()
        );
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows::Win32::Storage::FileSystem::{
                FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
            };
            opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
            // No writer or deleter can change the handle being verified.
            opts.share_mode(FILE_SHARE_READ.0);
        }
        let file = opts
            .open(path)
            .with_context(|| format!("Cannot open {}", path.display()))?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && !is_reparse(&meta),
            "Not a regular local file: {}",
            path.display()
        );
        Ok(file)
    }

    pub(super) fn hash_reader(reader: &mut impl Read, limit: u64) -> Result<Hash> {
        transfer_and_hash(reader, &mut io::sink(), limit)
    }

    pub(super) fn transfer_and_hash(
        reader: &mut impl Read,
        writer: &mut impl Write,
        limit: u64,
    ) -> Result<Hash> {
        let mut digest = Sha256::new();
        let mut total = 0;
        let mut buf = [0u8; 64 * 1024];
        loop {
            let read = reader.read(&mut buf)?;
            if read == 0 {
                break;
            }
            total += read as u64;
            ensure!(total <= limit, "Installer payload exceeds its allowed size");
            writer.write_all(&buf[..read])?;
            digest.update(&buf[..read]);
        }
        Ok(digest.finalize().into())
    }

    fn validate_pe(file: &mut File, machine: u16, subsystem: u16) -> Result<()> {
        let size = file.metadata()?.len();
        pe_prefix(file, size, machine, subsystem)?;
        file.rewind()?;
        Ok(())
    }

    fn pe_prefix(
        reader: &mut impl Read,
        size: u64,
        machine: u16,
        subsystem: u16,
    ) -> Result<Vec<u8>> {
        ensure!(
            (256..=MAX_EXE).contains(&size),
            "Invalid Windows executable size"
        );
        let mut dos = vec![0u8; 64];
        reader.read_exact(&mut dos)?;
        ensure!(&dos[..2] == b"MZ", "Missing Windows executable header");
        let pe_offset = u64::from(u32::from_le_bytes(dos[60..64].try_into()?));
        ensure!(
            (64..=MAX_PE_OFFSET).contains(&pe_offset) && pe_offset + 24 + 70 <= size,
            "Invalid Portable Executable header offset"
        );
        dos.resize(pe_offset as usize + 94, 0);
        reader.read_exact(&mut dos[64..])?;
        let header = &dos[pe_offset as usize..];
        ensure!(&header[..4] == b"PE\0\0", "Not a Portable Executable");
        let word = |offset: usize| u16::from_le_bytes([header[offset], header[offset + 1]]);
        ensure!(
            word(4) == machine,
            "Application architecture does not match this installer"
        );
        let section_count = u64::from(word(6));
        let optional_size = u64::from(word(20));
        let flags = word(22);
        ensure!(
            flags & 0x0002 != 0 && flags & 0x2000 == 0,
            "The installer expected an EXE, not a DLL"
        );
        ensure!(
            (1..=96).contains(&section_count)
                && optional_size >= 70
                && pe_offset + 24 + optional_size + section_count * 40 <= size,
            "Invalid Portable Executable sections"
        );
        let expected_magic = if machine == 0x014c { 0x010b } else { 0x020b };
        ensure!(
            word(24) == expected_magic && word(24 + 68) == subsystem,
            "Unexpected Windows executable subsystem"
        );
        Ok(dos)
    }

    fn verify(path: &Path, expected: Hash, machine: u16, subsystem: u16) -> Result<()> {
        let mut file = open_regular(path)?;
        validate_pe(&mut file, machine, subsystem)
            .with_context(|| format!("Invalid application executable: {}", path.display()))?;
        ensure!(
            hash_reader(&mut file, MAX_EXE)? == expected,
            "Application file does not match this installer: {}",
            path.display()
        );
        Ok(())
    }

    #[cfg(any(test, not(feature = "windows-setup-embedded")))]
    fn copy_checked(
        src: &Path,
        out: &Path,
        expected: Hash,
        machine: u16,
        subsystem: u16,
    ) -> Result<()> {
        let mut input = open_regular(src)?;
        validate_pe(&mut input, machine, subsystem)
            .with_context(|| format!("Invalid application executable: {}", src.display()))?;
        let mut output = OpenOptions::new().write(true).create_new(true).open(out)?;
        ensure!(
            transfer_and_hash(&mut input, &mut output, MAX_EXE)? == expected,
            "Application payload failed its integrity check: {}",
            src.display()
        );
        output.sync_all()?;
        Ok(())
    }

    pub(super) fn verify_payload(payload: &Path, expected: Expected) -> Result<()> {
        check_directory(payload)?;
        verify(&payload.join(GUI), expected.gui, expected.machine, 2)?;
        verify(&payload.join(CLI), expected.cli, expected.machine, 3)?;
        if let Some(expected) = expected.notices {
            let mut notices = open_regular(&payload.join(NOTICES))?;
            ensure!(
                hash_reader(&mut notices, MAX_NOTICES)? == expected,
                "Third-party notices do not match this installer"
            );
        }
        if let Some(expected) = expected.tools {
            let mut tools = open_regular(&payload.join(portable_tools::ARCHIVE))?;
            ensure!(
                hash_reader(&mut tools, portable_tools::MAX_PACKED)? == expected,
                "Local tools archive does not match this installer"
            );
            tools.rewind()?;
            portable_tools::process(
                tools,
                portable_tools::Destination::VerifyInstall(&payload.join("tools")),
            )?;
        }
        Ok(())
    }

    #[cfg(any(test, not(feature = "windows-setup-embedded")))]
    fn prepare_companions(payload: &Path, stage: Option<&Path>, expected: Expected) -> Result<()> {
        ensure!(
            expected.tools.is_none(),
            "Bundled tools require the standalone installation package"
        );
        let Some(stage) = stage else {
            return verify_payload(payload, expected);
        };
        check_directory(payload)?;
        copy_checked(
            &payload.join(GUI),
            &stage.join(GUI),
            expected.gui,
            expected.machine,
            2,
        )?;
        copy_checked(
            &payload.join(CLI),
            &stage.join(CLI),
            expected.cli,
            expected.machine,
            3,
        )?;
        if let Some(expected) = expected.notices {
            let mut file = open_regular(&payload.join(NOTICES))?;
            let mut dest = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(stage.join(NOTICES))?;
            ensure!(
                transfer_and_hash(&mut file, &mut dest, MAX_NOTICES)? == expected,
                "Third-party notices do not match this installer"
            );
            dest.sync_all()?;
        }
        Ok(())
    }

    /// Process the exact known archive members and the optional pinned tool pack.
    #[cfg(any(test, feature = "windows-setup-embedded"))]
    pub(super) fn prepare_embedded(
        bytes: &[u8],
        stage: Option<&Path>,
        expected: Expected,
    ) -> Result<()> {
        const MAX_BUNDLE: usize = 768 * 1024 * 1024;
        let notices = expected
            .notices
            .context("Missing pinned third-party notices checksum")?;
        ensure!(
            bytes.len() <= MAX_BUNDLE,
            "Embedded installation package is too large"
        );
        let mut zip = zip::ZipArchive::new(io::Cursor::new(bytes))
            .context("The embedded installation package is corrupt")?;
        ensure!(
            zip.len() == 3 + usize::from(expected.tools.is_some()),
            "Unexpected files in the embedded installation package"
        );
        let mut seen = 0;
        for index in 0..zip.len() {
            let mut file = zip
                .by_index(index)
                .context("Cannot read the embedded installation package")?;
            let (id, name, pin, subsystem, limit) = match file.name_raw() {
                name if name == GUI.as_bytes() => (1, GUI, expected.gui, Some(2), MAX_EXE),
                name if name == CLI.as_bytes() => (2, CLI, expected.cli, Some(3), MAX_EXE),
                name if name == NOTICES.as_bytes() => (4, NOTICES, notices, None, MAX_NOTICES),
                name if name == portable_tools::ARCHIVE.as_bytes() => (
                    8,
                    portable_tools::ARCHIVE,
                    expected.tools.context("Unexpected tool archive")?,
                    None,
                    portable_tools::MAX_PACKED,
                ),
                _ => anyhow::bail!("An unexpected file name is present in the embedded package"),
            };
            ensure!(seen & id == 0, "Duplicate file in embedded package: {name}");
            seen |= id;
            ensure!(
                file.is_file()
                    && !file.is_symlink()
                    && !file.encrypted()
                    && matches!(
                        file.compression(),
                        zip::CompressionMethod::Stored | zip::CompressionMethod::Deflated
                    )
                    && (4..=limit).contains(&file.size()),
                "Invalid embedded package entry: {name}"
            );
            let size = file.size();
            if id == 8 {
                let mut data = Vec::new();
                file.by_ref().take(size + 1).read_to_end(&mut data)?;
                ensure!(
                    data.len() as u64 == size && Sha256::digest(&data).as_slice() == pin,
                    "Embedded local tools archive is corrupt"
                );
                if let Some(stage) = stage {
                    let mut out = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(stage.join(name))?;
                    out.write_all(&data)?;
                    out.sync_all()?;
                    portable_tools::process(
                        io::Cursor::new(data),
                        portable_tools::Destination::Install(&stage.join("tools")),
                    )?;
                } else {
                    portable_tools::process(
                        io::Cursor::new(data),
                        portable_tools::Destination::VerifyOnly,
                    )?;
                }
                continue;
            }
            let prefix = match subsystem {
                Some(subsystem) => pe_prefix(&mut file, size, expected.machine, subsystem)
                    .with_context(|| format!("Invalid embedded executable: {name}"))?,
                None => {
                    let mut signature = vec![0; 4];
                    file.read_exact(&mut signature)?;
                    ensure!(
                        signature == b"PK\x03\x04",
                        "The embedded third-party notices are not a ZIP"
                    );
                    signature
                }
            };
            let mut input = io::Cursor::new(prefix).chain(file);
            let actual = if let Some(stage) = stage {
                let mut out = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(stage.join(name))?;
                let hash = transfer_and_hash(&mut input, &mut out, size)?;
                out.sync_all()?;
                hash
            } else {
                hash_reader(&mut input, size)?
            };
            ensure!(actual == pin, "Embedded installer file is corrupt: {name}");
        }
        ensure!(
            seen == if expected.tools.is_some() { 15 } else { 7 },
            "The embedded installer is missing required files"
        );
        Ok(())
    }

    #[cfg(any(test, not(feature = "windows-setup-embedded")))]
    pub(super) fn install_bundle(
        payload: &Path,
        dir: &Path,
        expected: Expected,
        move_directory: impl Fn(&Path, &Path) -> Result<()>,
    ) -> Result<PathBuf> {
        install_with(
            dir,
            expected,
            |stage| prepare_companions(payload, stage, expected),
            move_directory,
        )
    }

    /// Publish a version-specific directory atomically. Never mutate an older
    /// version in place or delete files owned by the user.
    pub(super) fn install_with(
        dir: &Path,
        expected: Expected,
        initialize: impl FnOnce(Option<&Path>) -> Result<()>,
        move_directory: impl Fn(&Path, &Path) -> Result<()>,
    ) -> Result<PathBuf> {
        make_child_dir(dir)?;
        let release = dir.join(release_name(expected));
        if metadata_if_present(&release)?.is_some() {
            initialize(None)?;
            verify_payload(&release, expected).context(
                "An existing install is incomplete or modified; no files were overwritten",
            )?;
            return Ok(release);
        }

        let staged = tempfile::Builder::new()
            .prefix(".clerk-stage-")
            .tempdir_in(dir)?;
        initialize(Some(staged.path()))?;
        match move_directory(staged.path(), &release) {
            Ok(()) => (),
            Err(error) => {
                if metadata_if_present(&release)?.is_none() {
                    return Err(error).context("Cannot complete the installation");
                }
                // A concurrent run may have finished the same version.
                verify_payload(&release, expected)
                    .context("An existing install was not overwritten")?;
                return Ok(release);
            }
        }
        verify_payload(&release, expected)
            .context("Could not verify installed application files")?;
        Ok(release)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn pe(machine: u16, subsystem: u16, marker: u8) -> Vec<u8> {
            let mut file = vec![0u8; 512];
            file[..2].copy_from_slice(b"MZ");
            file[60..64].copy_from_slice(&128_u32.to_le_bytes());
            file[128..132].copy_from_slice(b"PE\0\0");
            file[132..134].copy_from_slice(&machine.to_le_bytes());
            file[134..136].copy_from_slice(&1_u16.to_le_bytes());
            file[148..150].copy_from_slice(&112_u16.to_le_bytes());
            file[150..152].copy_from_slice(&2_u16.to_le_bytes());
            file[152..154].copy_from_slice(&0x020b_u16.to_le_bytes());
            file[220..222].copy_from_slice(&subsystem.to_le_bytes());
            file[500] = marker;
            file
        }

        fn make_payload(path: &Path, marker: u8) -> Result<Expected> {
            make_child_dir(path)?;
            let gui = pe(0x8664, 2, marker);
            let cli = pe(0x8664, 3, marker);
            fs::write(path.join(GUI), &gui)?;
            fs::write(path.join(CLI), &cli)?;
            Ok(Expected {
                gui: Sha256::digest(gui).into(),
                cli: Sha256::digest(cli).into(),
                notices: None,
                tools: None,
                machine: 0x8664,
            })
        }

        fn no_replace(src: &Path, dest: &Path) -> Result<()> {
            if metadata_if_present(dest)?.is_some() {
                anyhow::bail!("Destination already exists");
            }
            fs::rename(src, dest)?;
            Ok(())
        }

        fn compressed_zip(entries: &[(&str, &[u8])]) -> Result<Vec<u8>> {
            let mut writer = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for &(name, bytes) in entries {
                writer.start_file(name, options)?;
                writer.write_all(bytes)?;
            }
            Ok(writer.finish()?.into_inner())
        }

        #[test]
        fn embedded_bundle_verifies_and_installs_exact_files_and_notices() -> Result<()> {
            let dir = tempfile::tempdir()?;
            let gui = pe(0x8664, 2, 21);
            let cli = pe(0x8664, 3, 23);
            let notices = compressed_zip(&[("Read me.txt", b"Third-party notices")])?;
            let expected = Expected {
                gui: Sha256::digest(&gui).into(),
                cli: Sha256::digest(&cli).into(),
                notices: Some(Sha256::digest(&notices).into()),
                tools: None,
                machine: 0x8664,
            };
            let zip = compressed_zip(&[(GUI, &gui), (CLI, &cli), (NOTICES, &notices)])?;
            prepare_embedded(&zip, None, expected)?;
            assert_eq!(fs::read_dir(dir.path())?.count(), 0);
            let root = dir.path().join("The Clerk");
            let installed = install_with(
                &root,
                expected,
                |stage| prepare_embedded(&zip, stage, expected),
                no_replace,
            )?;
            assert_eq!(fs::read(installed.join(GUI))?, gui);
            assert_eq!(fs::read(installed.join(CLI))?, cli);
            assert_eq!(fs::read(installed.join(NOTICES))?, notices);
            Ok(())
        }

        #[test]
        fn optional_pinned_tool_pack_installs_with_app_and_rejects_modified_tools() -> Result<()> {
            let dir = tempfile::tempdir()?;
            let gui = pe(0x8664, 2, 21);
            let cli = pe(0x8664, 3, 23);
            let notices = compressed_zip(&[("Read me.txt", b"Third-party notices")])?;
            let tools = compressed_zip(&[
                ("bin/pdfinfo.exe", b"fixture pdfinfo"),
                ("bin/pdftoppm.exe", b"fixture pdftoppm"),
                ("bin/pdftotext.exe", b"fixture pdftotext"),
                ("bin/tesseract.exe", b"fixture tesseract"),
                ("tessdata/eng.traineddata", b"fixture traineddata"),
                ("tessdata/pdf.ttf", b"fixture font"),
                ("licenses/source-notices.txt", b"fixture license"),
            ])?;
            let expected = Expected {
                gui: Sha256::digest(&gui).into(),
                cli: Sha256::digest(&cli).into(),
                notices: Some(Sha256::digest(&notices).into()),
                tools: Some(Sha256::digest(&tools).into()),
                machine: 0x8664,
            };
            let zip = compressed_zip(&[
                (GUI, &gui),
                (CLI, &cli),
                (NOTICES, &notices),
                (portable_tools::ARCHIVE, &tools),
            ])?;
            prepare_embedded(&zip, None, expected)?;
            assert_eq!(fs::read_dir(dir.path())?.count(), 0);
            let root = dir.path().join("The Clerk");
            let install = || {
                install_with(
                    &root,
                    expected,
                    |stage| prepare_embedded(&zip, stage, expected),
                    no_replace,
                )
            };
            let release = install()?;
            assert_eq!(
                fs::read(release.join("tools/bin/pdfinfo.exe"))?,
                b"fixture pdfinfo"
            );
            assert_eq!(install()?, release);
            assert_ne!(
                release_name(expected),
                release_name(Expected {
                    tools: None,
                    ..expected
                })
            );
            fs::write(release.join("tools/bin/pdfinfo.exe"), b"fixture tamper!")?;
            assert!(install().is_err());
            assert_eq!(
                fs::read(release.join("tools/bin/pdfinfo.exe"))?,
                b"fixture tamper!"
            );
            Ok(())
        }

        #[test]
        fn embedded_bundle_rejects_tampering_and_unsafe_names_without_installing() -> Result<()> {
            let dir = tempfile::tempdir()?;
            let gui = pe(0x8664, 2, 21);
            let cli = pe(0x8664, 3, 23);
            let notices = compressed_zip(&[("Read me.txt", b"Third-party notices")])?;
            let swapped = compressed_zip(&[("Read me.txt", b"Different notices")])?;
            let expected = Expected {
                gui: Sha256::digest(&gui).into(),
                cli: Sha256::digest(&cli).into(),
                notices: Some(Sha256::digest(&notices).into()),
                tools: None,
                machine: 0x8664,
            };
            let root = dir.path().join("The Clerk");
            for zip in [
                compressed_zip(&[(GUI, &gui), (CLI, &cli), (NOTICES, &swapped)])?,
                compressed_zip(&[(GUI, &gui), (CLI, &cli), ("../../outside.zip", &notices)])?,
            ] {
                assert!(install_with(
                    &root,
                    expected,
                    |stage| prepare_embedded(&zip, stage, expected),
                    no_replace,
                )
                .is_err());
                assert_eq!(fs::read_dir(&root)?.count(), 0);
                assert!(!dir.path().join("outside.zip").exists());
            }
            Ok(())
        }

        #[test]
        fn installs_reuses_and_upgrades_without_touching_an_old_release() -> Result<()> {
            let dir = tempfile::tempdir()?;
            let payload = dir.path().join("payload");
            let install_dir = dir.path().join("The Clerk");
            let pinned = make_payload(&payload, 19)?;
            let first = install_bundle(&payload, &install_dir, pinned, no_replace)?;
            assert_eq!(
                first,
                install_bundle(&payload, &install_dir, pinned, no_replace)?
            );
            fs::write(first.join("user-owned.txt"), "keep me")?;
            let next = install_bundle(
                &payload,
                &install_dir,
                make_payload(&payload, 83)?,
                no_replace,
            )?;
            assert_ne!(first, next);
            assert_eq!(fs::read(first.join("user-owned.txt"))?, b"keep me");
            assert_eq!(fs::read(next.join(GUI))?, pe(0x8664, 2, 83));
            Ok(())
        }

        #[test]
        fn rejects_wrong_digest_type_and_subsystem_before_publish() -> Result<()> {
            let dir = tempfile::tempdir()?;
            let payload = dir.path().join("payload");
            let install_dir = dir.path().join("The Clerk");
            let pinned = make_payload(&payload, 19)?;
            for invalid in [
                pe(0x8664, 3, 19),
                pe(0xaa64, 2, 19),
                pe(0x8664, 2, 20),
                b"not an exe".to_vec(),
            ] {
                fs::write(payload.join(GUI), invalid)?;
                assert!(install_bundle(&payload, &install_dir, pinned, no_replace).is_err());
                assert_eq!(fs::read_dir(&install_dir)?.count(), 0);
            }
            assert_eq!(parse_hash(&format_hash(&pinned.gui))?, pinned.gui);
            assert!(parse_hash("é").is_err());
            assert!(parse_hash(&"Z".repeat(64)).is_err());
            Ok(())
        }

        #[test]
        fn custom_child_only_contains_verified_release_and_keeps_user_files() -> Result<()> {
            let dir = tempfile::tempdir()?;
            let parent = dir.path().join("My custom install folder");
            fs::create_dir(&parent)?;
            let sibling = parent.join("existing.txt");
            fs::write(&sibling, "user file")?;
            let install_dir = custom_child(&parent)?;
            assert_eq!(install_dir, parent.join(INSTALL_NAME));
            assert!(!install_dir.exists());
            let payload = dir.path().join("payload");
            let pinned = make_payload(&payload, 21)?;
            let release = install_bundle(&payload, &install_dir, pinned, no_replace)?;
            assert_eq!(custom_child(&parent)?, install_dir);
            assert_eq!(
                install_bundle(&payload, &install_dir, pinned, no_replace)?,
                release
            );
            assert_eq!(release.parent(), Some(install_dir.as_path()));
            assert_eq!(fs::read(sibling)?, b"user file");
            assert_eq!(fs::read(payload.join(GUI))?, pe(0x8664, 2, 21));
            let occupied = dir.path().join("Occupied");
            fs::create_dir(&occupied)?;
            let user_file = occupied.join(INSTALL_NAME);
            fs::write(&user_file, "not an app folder")?;
            assert!(custom_child(&occupied).is_err());
            assert_eq!(fs::read(user_file)?, b"not an app folder");
            Ok(())
        }

        #[test]
        fn refuses_to_overwrite_a_changed_existing_install() -> Result<()> {
            let dir = tempfile::tempdir()?;
            let payload = dir.path().join("payload");
            let install_dir = dir.path().join("The Clerk");
            let pinned = make_payload(&payload, 19)?;
            let first = install_bundle(&payload, &install_dir, pinned, no_replace)?;
            fs::write(first.join(GUI), b"modified")?;
            assert!(install_bundle(&payload, &install_dir, pinned, no_replace).is_err());
            assert_eq!(fs::read(first.join(GUI))?, b"modified");
            Ok(())
        }

        #[cfg(unix)]
        #[test]
        fn refuses_symlink_destinations_and_payloads() -> Result<()> {
            let dir = tempfile::tempdir()?;
            let payload = dir.path().join("payload");
            let install_dir = dir.path().join("The Clerk");
            let pinned = make_payload(&payload, 19)?;
            let elsewhere = dir.path().join("elsewhere");
            fs::create_dir(&elsewhere)?;
            std::os::unix::fs::symlink(&elsewhere, &install_dir)?;
            assert!(custom_child(dir.path()).is_err());
            assert!(custom_child(&install_dir).is_err());
            assert!(install_bundle(&payload, &install_dir, pinned, no_replace).is_err());
            assert_eq!(fs::read_dir(&elsewhere)?.count(), 0);
            fs::remove_file(&install_dir)?;
            fs::rename(payload.join(CLI), elsewhere.join(CLI))?;
            std::os::unix::fs::symlink(elsewhere.join(CLI), payload.join(CLI))?;
            assert!(install_bundle(&payload, &install_dir, pinned, no_replace).is_err());
            Ok(())
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::{OsStr, OsString};
    use std::fs::{File, OpenOptions};
    use std::io::{Read, Write};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::{Component, Path, PathBuf, Prefix};
    use std::process::Command;

    use anyhow::{bail, ensure, Context, Result};
    use tempfile::NamedTempFile;
    use windows::core::{w, Interface, GUID, PCWSTR};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        GetDriveTypeW, MoveFileExW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, MOVEFILE_REPLACE_EXISTING,
        MOVEFILE_WRITE_THROUGH,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IPersistFile,
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, STGM_READ, STGM_SHARE_DENY_WRITE,
    };
    use windows::Win32::UI::Shell::{
        FOLDERID_LocalAppData, FOLDERID_Programs, IShellLinkW, SHGetKnownFolderPath, ShellLink,
        KF_FLAG_DONT_VERIFY, SLGP_RAWPATH,
    };

    use super::bundle::{self, Expected, Hash, CLI, GUI, INSTALL_NAME};
    use super::{SetupOptions, SetupReport};

    const MANAGED_LINK: &str = ".clerk-start-menu-link";
    const LINK_RECORD_HEADER: &str = "the-clerk-link-v1";
    const LINK_LIMIT: u64 = 1024 * 1024;

    pub fn default_install_dir() -> Result<PathBuf> {
        Ok(known_folder(&FOLDERID_LocalAppData)?
            .join("Programs")
            .join(INSTALL_NAME))
    }

    #[cfg(feature = "windows-setup-embedded")]
    static EMBEDDED: &[u8] = include_bytes!(env!("CLERK_SETUP_EMBEDDED_ZIP"));

    /// Verify the bundled payload without making changes to the computer.
    pub fn verify_bundle() -> Result<()> {
        let pinned = expected_payload()?;
        #[cfg(feature = "windows-setup-embedded")]
        {
            bundle::prepare_embedded(EMBEDDED, None, pinned)
        }
        #[cfg(not(feature = "windows-setup-embedded"))]
        {
            verify_companions(pinned).map(|_| ())
        }
    }

    /// Inspect a selected parent without writing anything to it. Both the
    /// picker and installation show/use this exact child, not the parent itself.
    pub fn custom_install_dir(parent: &Path) -> Result<PathBuf> {
        validate_custom_parent_path(parent)?;
        check_dir_chain(parent)?;
        bundle::custom_child(parent)
    }

    pub fn install(options: &SetupOptions) -> Result<SetupReport> {
        install_into(options, default_install_dir()?, false)
    }

    pub fn install_at(options: &SetupOptions, parent: &Path) -> Result<SetupReport> {
        install_into(options, custom_install_dir(parent)?, true)
    }

    fn install_into(options: &SetupOptions, root: PathBuf, custom: bool) -> Result<SetupReport> {
        let pinned = expected_payload()?;
        #[cfg(not(feature = "windows-setup-embedded"))]
        let payload = verify_companions(pinned)?;
        let parent = root.parent().context("Missing install parent folder")?;
        // The picker performs read-only preflight, but on the worker hold the
        // ordinary directory handles until writes finish. No share-delete keeps
        // a directory from being swapped for a junction after we check it.
        let _custom_guards = if custom {
            let mut held = lock_custom_parent(parent)?;
            bundle::make_child_dir(&root)
                .context("Choose an install folder your Windows account can write to")?;
            held.push(lock_directory(&root)?);
            held
        } else {
            let local = parent
                .parent()
                .context("Missing per-user application data folder")?;
            check_dir_chain(local)?;
            bundle::make_child_dir(parent)?;
            Vec::new()
        };
        let commit = |from: &Path, to: &Path| move_path(from, to, false);
        #[cfg(feature = "windows-setup-embedded")]
        let release = bundle::install_with(
            &root,
            pinned,
            |stage| bundle::prepare_embedded(EMBEDDED, stage, pinned),
            commit,
        )?;
        #[cfg(not(feature = "windows-setup-embedded"))]
        let release = bundle::install_bundle(&payload, &root, pinned, commit)?;
        let mut report = SetupReport {
            install_dir: root,
            gui_path: release.join(GUI),
            cli_path: release.join(CLI),
            shortcut_created: false,
            launched: false,
            warnings: Vec::new(),
        };

        if options.start_menu_shortcut {
            // Run Shell COM on a fresh thread. The host UI may already have a
            // different COM apartment, and we must never uninitialize it.
            let target = report.gui_path.clone();
            let dir = report.install_dir.clone();
            match std::thread::Builder::new()
                .name("clerk-start-menu".into())
                .spawn(move || make_start_menu_link(&dir, &target))
            {
                Ok(thread) => match thread.join() {
                    Ok(Ok(())) => report.shortcut_created = true,
                    Ok(Err(error)) => report
                        .warnings
                        .push(format!("Start Menu shortcut not added: {error:#}")),
                    Err(_) => report
                        .warnings
                        .push("Start Menu shortcut could not be added".into()),
                },
                Err(error) => report
                    .warnings
                    .push(format!("Start Menu shortcut not added: {error}")),
            }
        }
        if options.launch {
            match Command::new(&report.gui_path).current_dir(&release).spawn() {
                Ok(_) => report.launched = true,
                Err(error) => report.warnings.push(format!(
                    "The Clerk was installed, but could not open: {error}"
                )),
            }
        }
        Ok(report)
    }

    fn expected_payload() -> Result<Expected> {
        // Known bytes in the setup binary are the trust anchor. A checksum
        // sitting beside the payload would not detect replacement of both.
        let gui = option_env!("CLERK_SETUP_GUI_SHA256")
            .context("This setup build has no pinned GUI checksum and cannot install files")?;
        let cli = option_env!("CLERK_SETUP_CLI_SHA256").context(
            "This setup build has no pinned command-line checksum and cannot install files",
        )?;
        let machine = match std::env::consts::ARCH {
            "x86_64" => 0x8664,
            "aarch64" => 0xaa64,
            "x86" => 0x014c,
            _ => bail!("This Windows architecture is not supported by The Clerk Setup"),
        };
        Ok(Expected {
            gui: bundle::parse_hash(gui)?,
            cli: bundle::parse_hash(cli)?,
            notices: option_env!("CLERK_SETUP_NOTICES_SHA256")
                .map(bundle::parse_hash)
                .transpose()?,
            tools: option_env!("CLERK_SETUP_TOOLS_SHA256")
                .map(bundle::parse_hash)
                .transpose()?,
            machine,
        })
    }

    #[cfg(not(feature = "windows-setup-embedded"))]
    fn verify_companions(pinned: Expected) -> Result<PathBuf> {
        let exe = std::env::current_exe().context("Cannot locate the setup launcher")?;
        let exe_folder = exe
            .parent()
            .context("Cannot locate the setup bundle folder")?;
        check_dir_chain(exe_folder)?;
        let payload = exe_folder.join("payload");
        bundle::verify_payload(&payload, pinned).context(
            "This companion installer needs its complete payload folder next to Setup.exe",
        )?;
        Ok(payload)
    }

    fn wide(path: &Path) -> Result<Vec<u16>> {
        let mut value: Vec<_> = path.as_os_str().encode_wide().collect();
        ensure!(
            !value.contains(&0),
            "A Windows path cannot contain NUL characters"
        );
        value.push(0);
        Ok(value)
    }

    fn known_folder(id: &GUID) -> Result<PathBuf> {
        // SAFETY: The GUID is a known-folder identifier and the null token
        // requests the current user. Shell allocates an owned UTF-16 buffer.
        let raw = unsafe { SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY, HANDLE::default()) }
            .context("Windows could not locate a per-user folder")?;
        ensure!(
            !raw.is_null(),
            "Windows returned an empty per-user folder path"
        );
        // SAFETY: Copy the NUL-terminated path before freeing it via COM.
        let path = PathBuf::from(unsafe { OsString::from_wide(raw.as_wide()) });
        unsafe { CoTaskMemFree(Some(raw.0.cast())) };
        local_drive_root(&path)?;
        Ok(path)
    }

    fn local_drive_root(path: &Path) -> Result<PathBuf> {
        let mut parts = path.components();
        let prefix = match parts.next() {
            Some(Component::Prefix(p))
                if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) =>
            {
                p.as_os_str()
            }
            _ => bail!("The setup bundle and install folders must be on a local drive"),
        };
        ensure!(
            matches!(parts.next(), Some(Component::RootDir)),
            "Expected an absolute Windows path"
        );
        let root = PathBuf::from(prefix).join(Path::new("\\"));
        let text = wide(&root)?;
        // SAFETY: text is a live NUL-terminated, absolute drive root.
        let drive = unsafe { GetDriveTypeW(PCWSTR(text.as_ptr())) };
        // DRIVE_REMOVABLE=2, DRIVE_FIXED=3; network paths are not permitted.
        ensure!(
            matches!(drive, 2 | 3),
            "The setup bundle and install folders must be on a local drive"
        );
        Ok(root)
    }

    fn check_dir_chain(path: &Path) -> Result<()> {
        let mut current = local_drive_root(path)?;
        bundle::check_directory(&current)?;
        for part in path.components().skip(2) {
            match part {
                Component::Normal(segment) => current.push(segment),
                _ => bail!("An install folder contains an unsafe path component"),
            }
            bundle::check_directory(&current)?;
        }
        Ok(())
    }

    fn safe_parent_segment(segment: &OsStr) -> bool {
        let component: Vec<_> = segment.encode_wide().collect();
        if component.is_empty()
            || component.last().is_some_and(|c| matches!(*c, 32 | 46))
            || component
                .iter()
                .any(|&c| matches!(c, 0..=31 | 34 | 42 | 47 | 58 | 60 | 62 | 63 | 92 | 124))
        {
            return false;
        }
        // Win32 recognizes DOS devices even with filename extensions.
        let name = segment.to_string_lossy();
        let stem = name
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end()
            .to_ascii_uppercase();
        !matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
        ) && !["COM", "LPT"].iter().any(|prefix| {
            stem.strip_prefix(prefix).is_some_and(|n| {
                matches!(
                    n,
                    "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        })
    }

    fn validate_custom_parent_path(path: &Path) -> Result<()> {
        let mut parts = path.components();
        ensure!(
            matches!(parts.next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
                && matches!(parts.next(), Some(Component::RootDir)),
            "Choose a folder on a local drive, not a network, relative, or device path"
        );
        let rest = parts.clone();
        ensure!(
            parts.next().is_some(),
            "Choose a folder below the root of the drive"
        );
        ensure!(
            rest.clone()
                .all(|p| matches!(p, Component::Normal(s) if safe_parent_segment(s))),
            "The selected folder contains an unsafe Windows path component"
        );
        Ok(())
    }

    fn lock_directory(path: &Path) -> Result<File> {
        let handle = OpenOptions::new()
            .read(true)
            // List access participates in Win32 sharing checks; a metadata-
            // only handle would not prevent rename/deletion.
            .access_mode((FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES).0)
            .share_mode(FILE_SHARE_READ.0)
            .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
            .open(path)
            .with_context(|| format!("Cannot safely open install folder: {}", path.display()))?;
        bundle::check_directory_metadata(path, &handle.metadata()?)?;
        Ok(handle)
    }

    fn lock_custom_parent(path: &Path) -> Result<Vec<File>> {
        validate_custom_parent_path(path)?;
        let mut current = local_drive_root(path)?;
        bundle::check_directory(&current)?;
        let mut handles = Vec::new();
        for part in path.components().skip(2) {
            let Component::Normal(segment) = part else {
                bail!("An install folder contains an unsafe path component");
            };
            current.push(segment);
            handles.push(lock_directory(&current)?);
        }
        Ok(handles)
    }

    fn move_path(from: &Path, to: &Path, replace_file: bool) -> Result<()> {
        let from = wide(from)?;
        let to = wide(to)?;
        let flags = if replace_file {
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH
        } else {
            MOVEFILE_WRITE_THROUGH
        };
        // SAFETY: Both buffers contain absolute NUL-terminated paths. All
        // moves are same-directory/volume with a previously inspected target.
        unsafe { MoveFileExW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr()), flags) }
            .context("Windows could not publish the new file")
    }

    struct Apartment;
    impl Apartment {
        fn initialize() -> Result<Self> {
            // SAFETY: Called on this installer's own worker thread. Drop
            // balances the initialization count on that same thread.
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
            Ok(Self)
        }
    }
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: Apartment initialization succeeded on this thread.
            unsafe { CoUninitialize() };
        }
    }

    fn write_link(path: &Path, target: &Path) -> Result<()> {
        let _apartment = Apartment::initialize()?;
        let file = wide(path)?;
        let work = wide(target.parent().context("Missing application directory")?)?;
        let target = wide(target)?;
        // SAFETY: The ShellLink class provides this interface. Values handed
        // to it are local, NUL-terminated absolute paths, not command lines.
        unsafe {
            let shortcut: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            shortcut.SetPath(PCWSTR(target.as_ptr()))?;
            shortcut.SetWorkingDirectory(PCWSTR(work.as_ptr()))?;
            shortcut.SetIconLocation(PCWSTR(target.as_ptr()), 0)?;
            shortcut.SetDescription(w!("The Clerk"))?;
            let persist: IPersistFile = shortcut.cast()?;
            persist.Save(PCWSTR(file.as_ptr()), false)?;
        }
        Ok(())
    }

    fn shortcut_install_root(shortcut: &Path) -> Result<PathBuf> {
        let _apartment = Apartment::initialize()?;
        let file = wide(shortcut)?;
        let mut target = vec![0_u16; 32_768];
        // SAFETY: Load a previously verified owned link read-only. RAWPATH
        // returns the stored target without resolving or following it.
        unsafe {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            let persist: IPersistFile = link.cast()?;
            persist.Load(PCWSTR(file.as_ptr()), STGM_READ | STGM_SHARE_DENY_WRITE)?;
            link.GetPath(&mut target, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)?;
        }
        let end = target
            .iter()
            .position(|&unit| unit == 0)
            .context("Shortcut target is too long")?;
        let executable = PathBuf::from(OsString::from_wide(&target[..end]));
        release_install_root(&executable)
    }

    fn release_install_root(executable: &Path) -> Result<PathBuf> {
        ensure!(
            executable.file_name() == Some(OsStr::new(GUI)),
            "Unrecognized shortcut target"
        );
        let release = executable
            .parent()
            .context("Shortcut target has no application folder")?;
        ensure!(
            release
                .file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| {
                    name.strip_prefix("app-").is_some_and(|hash| {
                        hash.len() == 32 && hash.bytes().all(|b| b.is_ascii_hexdigit())
                    })
                }),
            "Unrecognized shortcut application folder"
        );
        Ok(release
            .parent()
            .context("Shortcut target has no install folder")?
            .to_owned())
    }

    fn read_link_record(path: &Path) -> Result<Option<Vec<Hash>>> {
        if bundle::metadata_if_present(path)?.is_none() {
            return Ok(None);
        }
        let mut record = String::new();
        bundle::open_regular(path)?
            .take(257)
            .read_to_string(&mut record)?;
        ensure!(
            record.len() <= 256,
            "Shortcut ownership record is too large"
        );
        let mut lines = record.lines();
        ensure!(
            lines.next() == Some(LINK_RECORD_HEADER),
            "Unrecognized shortcut ownership record"
        );
        let known: Vec<_> = lines.map(bundle::parse_hash).collect::<Result<_>>()?;
        ensure!(
            (1..=2).contains(&known.len()) && record.ends_with('\n'),
            "Invalid shortcut ownership record"
        );
        Ok(Some(known))
    }

    fn make_start_menu_link(dir: &Path, executable: &Path) -> Result<()> {
        check_dir_chain(dir)?;
        let programs = known_folder(&FOLDERID_Programs)?;
        if bundle::metadata_if_present(&programs)?.is_none() {
            check_dir_chain(programs.parent().context("Missing Start Menu folder")?)?;
            bundle::make_child_dir(&programs)?;
        }
        check_dir_chain(&programs)?;
        let shortcut = programs.join("The Clerk.lnk");
        let record = dir.join(MANAGED_LINK);
        let known = read_link_record(&record)?;
        let previous = if bundle::metadata_if_present(&shortcut)?.is_some() {
            let mut existing = bundle::open_regular(&shortcut)?;
            let digest = bundle::hash_reader(&mut existing, LINK_LIMIT)?;
            ensure!(
                known
                    .as_ref()
                    .is_some_and(|hashes| hashes.contains(&digest)),
                "A shortcut named The Clerk already exists and was not overwritten"
            );
            ensure!(
                shortcut_install_root(&shortcut)? == dir,
                "The existing The Clerk shortcut points to a different install folder and was not overwritten"
            );
            Some(digest)
        } else {
            None
        };

        let temporary = tempfile::Builder::new()
            .prefix(".clerk-link-")
            .tempdir_in(&programs)?;
        let new_shortcut = temporary.path().join("The Clerk.lnk");
        write_link(&new_shortcut, executable)?;
        let digest = bundle::hash_reader(&mut bundle::open_regular(&new_shortcut)?, LINK_LIMIT)?;
        if Some(digest) == previous {
            return Ok(());
        }

        // Record both approved versions first. If interrupted during the
        // upgrade, either link can still be recognized on the next run.
        let mut marker = NamedTempFile::new_in(dir)?;
        writeln!(marker, "{LINK_RECORD_HEADER}")?;
        if let Some(previous) = previous {
            writeln!(marker, "{}", bundle::format_hash(&previous))?;
        }
        writeln!(marker, "{}", bundle::format_hash(&digest))?;
        marker.as_file().sync_all()?;
        let marker = marker.into_temp_path();
        move_path(&marker, &record, known.is_some())?;

        if let Some(previous) = previous {
            let actual = bundle::hash_reader(&mut bundle::open_regular(&shortcut)?, LINK_LIMIT)?;
            ensure!(
                actual == previous,
                "The existing shortcut changed and was not overwritten"
            );
        }
        move_path(&new_shortcut, &shortcut, previous.is_some())?;
        let installed_digest =
            bundle::hash_reader(&mut bundle::open_regular(&shortcut)?, LINK_LIMIT)?;
        ensure!(
            installed_digest == digest,
            "The Start Menu shortcut could not be verified"
        );
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn custom_parent_path_requires_an_ordinary_absolute_local_drive_path() {
            for allowed in [r"C:\Users\Alice\My Apps", r"D:\Software", r"E:\PDF ü"] {
                validate_custom_parent_path(Path::new(allowed)).unwrap();
            }
            for refused in [
                r"C:\",
                "C:relative",
                "relative",
                r"\Apps",
                r"\\host\share\Apps",
                r"\\?\C:\Apps",
                r"\\.\C:\Apps",
                r"C:\Apps\..\Documents",
                r"C:\Apps:stream",
                r"C:\Apps\NUL.txt",
                r"C:\Apps\LPT¹",
                r"C:\Apps.",
                "C:\\Apps ",
            ] {
                assert!(
                    validate_custom_parent_path(Path::new(refused)).is_err(),
                    "accepted {refused:?}"
                );
            }
        }

        #[test]
        fn recognizes_managed_shortcut_root_without_following_the_target() -> Result<()> {
            let root = Path::new(r"D:\My Apps\The Clerk");
            let release = root.join("app-123456789012345678901234567890ab");
            assert_eq!(release_install_root(&release.join(GUI))?, root);
            assert!(release_install_root(&root.join(GUI)).is_err());
            assert!(release_install_root(&release.join(CLI)).is_err());
            assert_ne!(
                release_install_root(&release.join(GUI))?,
                Path::new(r"C:\Other\The Clerk")
            );
            Ok(())
        }
    }
}

//! Per-user Windows setup engine for a companion payload bundle.
//! The packaged setup executable pins both payload hashes at build time;
//! setup never looks online for an installer or requests elevation.

use std::path::PathBuf;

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
pub fn verify_bundle() -> Result<()> {
    anyhow::bail!("The Clerk Setup is only available for Windows")
}

#[cfg(windows)]
pub use platform::{default_install_dir, install, verify_bundle};

#[cfg(any(windows, test))]
mod bundle {
    use std::fs::{self, File, Metadata, OpenOptions};
    use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
    use std::path::{Path, PathBuf};

    use anyhow::{ensure, Context, Result};
    use sha2::{Digest, Sha256};

    pub(super) const GUI: &str = "the-clerk-gui.exe";
    pub(super) const CLI: &str = "the-clerk.exe";
    const MAX_EXE: u64 = 512 * 1024 * 1024;
    const MAX_PE_OFFSET: u64 = 1024 * 1024;
    pub(super) type Hash = [u8; 32];

    #[derive(Clone, Copy)]
    pub(super) struct Expected {
        pub gui: Hash,
        pub cli: Hash,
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
        ensure!(
            metadata.is_dir() && !is_reparse(&metadata),
            "Expected an ordinary local directory, not a link: {}",
            path.display()
        );
        Ok(())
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

    fn transfer_and_hash(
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
        ensure!(
            (256..=MAX_EXE).contains(&size),
            "Invalid Windows executable size"
        );
        let mut dos = [0u8; 64];
        file.read_exact(&mut dos)?;
        ensure!(&dos[..2] == b"MZ", "Missing Windows executable header");
        let pe_offset = u64::from(u32::from_le_bytes(dos[60..64].try_into()?));
        ensure!(
            (64..=MAX_PE_OFFSET).contains(&pe_offset) && pe_offset + 24 + 70 <= size,
            "Invalid Portable Executable header offset"
        );
        file.seek(SeekFrom::Start(pe_offset))?;
        let mut header = [0u8; 94];
        file.read_exact(&mut header)?;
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
        file.rewind()?;
        Ok(())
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

    fn verified_release(release: &Path, expected: Expected) -> Result<()> {
        check_directory(release)?;
        verify(&release.join(GUI), expected.gui, expected.machine, 2)?;
        verify(&release.join(CLI), expected.cli, expected.machine, 3)?;
        Ok(())
    }

    pub(super) fn verify_payload(payload: &Path, expected: Expected) -> Result<()> {
        check_directory(payload)?;
        verify(&payload.join(GUI), expected.gui, expected.machine, 2)?;
        verify(&payload.join(CLI), expected.cli, expected.machine, 3)?;
        Ok(())
    }

    /// Install by atomically publishing a version-specific directory. Never
    /// mutate an older version in place or delete files owned by the user.
    pub(super) fn install_bundle(
        payload: &Path,
        dir: &Path,
        expected: Expected,
        move_directory: impl Fn(&Path, &Path) -> Result<()>,
    ) -> Result<PathBuf> {
        check_directory(payload)?;
        make_child_dir(dir)?;
        let release = dir.join(release_name(expected));
        if metadata_if_present(&release)?.is_some() {
            verify_payload(payload, expected)?;
            verified_release(&release, expected).context(
                "An existing install is incomplete or modified; no files were overwritten",
            )?;
            return Ok(release);
        }

        let staged = tempfile::Builder::new()
            .prefix(".clerk-stage-")
            .tempdir_in(dir)?;
        copy_checked(
            &payload.join(GUI),
            &staged.path().join(GUI),
            expected.gui,
            expected.machine,
            2,
        )?;
        copy_checked(
            &payload.join(CLI),
            &staged.path().join(CLI),
            expected.cli,
            expected.machine,
            3,
        )?;
        match move_directory(staged.path(), &release) {
            Ok(()) => (),
            Err(error) => {
                if metadata_if_present(&release)?.is_none() {
                    return Err(error).context("Cannot complete the installation");
                }
                // A concurrent run may have finished the same version.
                verified_release(&release, expected)
                    .context("An existing install was not overwritten")?;
                return Ok(release);
            }
        }
        verified_release(&release, expected)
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
    use std::ffi::OsString;
    use std::io::{Read, Write};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Component, Path, PathBuf, Prefix};
    use std::process::Command;

    use anyhow::{bail, ensure, Context, Result};
    use tempfile::NamedTempFile;
    use windows::core::{w, Interface, GUID, PCWSTR};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        GetDriveTypeW, MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IPersistFile,
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::{
        FOLDERID_LocalAppData, FOLDERID_Programs, IShellLinkW, SHGetKnownFolderPath, ShellLink,
        KF_FLAG_DONT_VERIFY,
    };

    use super::bundle::{self, Expected, Hash, CLI, GUI};
    use super::{SetupOptions, SetupReport};

    const MANAGED_LINK: &str = ".clerk-start-menu-link";
    const LINK_RECORD_HEADER: &str = "the-clerk-link-v1";
    const LINK_LIMIT: u64 = 1024 * 1024;

    pub fn default_install_dir() -> Result<PathBuf> {
        Ok(known_folder(&FOLDERID_LocalAppData)?
            .join("Programs")
            .join("The Clerk"))
    }

    /// Packaging smoke check. Reads the local companion files; makes no changes.
    pub fn verify_bundle() -> Result<()> {
        let (payload, pinned) = locate_payload()?;
        bundle::verify_payload(&payload, pinned)
    }

    pub fn install(options: &SetupOptions) -> Result<SetupReport> {
        let (payload, pinned) = locate_payload()?;
        bundle::verify_payload(&payload, pinned)?;

        let root = default_install_dir()?;
        let programs = root.parent().context("Missing per-user Programs folder")?;
        let local = programs
            .parent()
            .context("Missing per-user application data folder")?;
        check_dir_chain(local)?;
        bundle::make_child_dir(programs)?;
        let release = bundle::install_bundle(&payload, &root, pinned, |from, to| {
            move_path(from, to, false)
        })?;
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

    fn locate_payload() -> Result<(PathBuf, Expected)> {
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
        let exe = std::env::current_exe().context("Cannot locate the setup launcher")?;
        let exe_folder = exe
            .parent()
            .context("Cannot locate the setup bundle folder")?;
        check_dir_chain(exe_folder)?;
        Ok((
            exe_folder.join("payload"),
            Expected {
                gui: bundle::parse_hash(gui)?,
                cli: bundle::parse_hash(cli)?,
                machine,
            },
        ))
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
            let digest = bundle::hash_reader(&mut bundle::open_regular(&shortcut)?, LINK_LIMIT)?;
            ensure!(
                known
                    .as_ref()
                    .is_some_and(|hashes| hashes.contains(&digest)),
                "A shortcut named The Clerk already exists and was not overwritten"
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
}

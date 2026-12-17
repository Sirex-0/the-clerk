//! Run the app's known bundled helpers using absolute paths, without editing
//! system PATH or searching beside a document. Legacy PATH installs still work.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const TOOLS: &[&str] = &["pdfinfo", "pdftoppm", "pdftotext", "tesseract"];

fn plain(path: &Path, directory: bool) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Junctions and other reparse points can redirect a trusted path.
        if meta.file_attributes() & 0x400 != 0 {
            return false;
        }
    }
    if directory {
        meta.is_dir()
    } else {
        meta.is_file()
    }
}

fn root() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let tools = exe.parent()?.join("tools");
    plain(&tools, true).then_some(tools)
}

fn tool_at(root: &Path, name: &str) -> Option<PathBuf> {
    if !TOOLS.contains(&name) || !plain(root, true) {
        return None;
    }
    let bin = root.join("bin");
    if !plain(&bin, true) {
        return None;
    }
    let path = bin.join(if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    });
    plain(&path, false).then_some(path)
}

/// Resolve an allowlisted executable in this installed app's local tools.
pub fn bundled_tool(name: &str) -> Option<PathBuf> {
    tool_at(&root()?, name)
}

/// Resolve the app-local folder holding Tesseract language packs.
pub fn bundled_tessdata() -> Option<PathBuf> {
    let data = root()?.join("tessdata");
    plain(&data, true).then_some(data)
}

/// Create a command for a known PDF helper, falling back to the user's
/// configured command search path when the helper isn't bundled.
pub fn command(name: &str) -> Command {
    let bundled = bundled_tool(name);
    let mut command = Command::new(bundled.as_deref().unwrap_or_else(|| Path::new(name)));
    if bundled.is_some() && name == "tesseract" {
        if let Some(data) = bundled_tessdata() {
            command.env("TESSDATA_PREFIX", data);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        if TOOLS.contains(&name) || name == "ocrmypdf" {
            command.creation_flags(CREATE_NO_WINDOW);
        }
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_tool_lookup_is_allowlisted_and_does_not_follow_links() -> anyhow::Result<()> {
        let test = tempfile::tempdir()?;
        let root = test.path().join("tools");
        let bin = root.join("bin");
        fs::create_dir_all(&bin)?;
        let name = if cfg!(windows) {
            "pdfinfo.exe"
        } else {
            "pdfinfo"
        };
        let helper = bin.join(name);
        fs::write(&helper, b"fixture")?;
        assert_eq!(tool_at(&root, "pdfinfo"), Some(helper));
        assert!(tool_at(&root, "pdftoppm").is_none());
        assert!(tool_at(&root, "../tools/bin/pdfinfo").is_none());
        #[cfg(unix)]
        {
            let name = bin.join("pdftoppm");
            std::os::unix::fs::symlink(bin.join("pdfinfo"), name)?;
            assert!(tool_at(&root, "pdftoppm").is_none());
        }
        assert!(tool_at(&root, "soffice").is_none());
        Ok(())
    }
}

//! A private, bounded history of selected input paths. Disk access and file
//! checks happen off the GUI thread. It never reads a document's contents.

use std::{
    env,
    fs::{self, File},
    io::{self, Read, Write},
    path::{absolute, Path, PathBuf},
    sync::mpsc::{self, Receiver, SyncSender, TrySendError},
};

use anyhow::{ensure, Context, Result};
use eframe::egui::{
    self, vec2, Align, Button, Frame, Label, Layout, RichText, ScrollArea, Stroke, Ui,
};
use tempfile::NamedTempFile;

use super::{ACCENT, ERROR, INK, LINE, MUTED, SHEET};

const LIMIT: usize = 12;
const MAX_PATH_LEN: usize = 16 * 1024;
const MAX_FILE_LEN: usize = MAGIC.len() + 1 + LIMIT * (4 + MAX_PATH_LEN);
const MAGIC: &[u8] = b"The Clerk recent files\x01";
const FILENAME: &str = "recent-files.v1";

fn state_file() -> Option<PathBuf> {
    fn from_env(var: &str) -> Option<PathBuf> {
        env::var_os(var)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    }
    let dir = if cfg!(windows) {
        from_env("LOCALAPPDATA")?.join("The Clerk")
    } else if cfg!(target_os = "macos") {
        from_env("HOME")?.join("Library/Application Support/The Clerk")
    } else {
        from_env("XDG_STATE_HOME")
            .or_else(|| from_env("HOME").map(|p| p.join(".local/state")))?
            .join("the-clerk")
    };
    Some(dir.join(FILENAME))
}

fn valid_path(path: &Path) -> bool {
    path.is_absolute()
        && path
            .to_str()
            .is_some_and(|s| s.len() <= MAX_PATH_LEN && !s.contains('\0'))
}

fn same_path(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    } else {
        a == b
    }
}

fn decode(mut bytes: &[u8]) -> Result<Vec<PathBuf>> {
    bytes = bytes
        .strip_prefix(MAGIC)
        .context("Unrecognized recent file history")?;
    let (&count, mut bytes) = bytes
        .split_first()
        .context("Incomplete recent file history")?;
    ensure!(usize::from(count) <= LIMIT, "Too many history entries");
    let mut entries = Vec::with_capacity(usize::from(count));
    for _ in 0..count {
        let (length, text) = bytes.split_at_checked(4).context("Missing path length")?;
        let length = u32::from_le_bytes(length.try_into()?) as usize;
        ensure!(length <= MAX_PATH_LEN, "History path is too long");
        let (text, next) = text
            .split_at_checked(length)
            .context("Incomplete history path")?;
        let path = PathBuf::from(std::str::from_utf8(text)?);
        ensure!(valid_path(&path), "Invalid history path");
        if !entries.iter().any(|old: &PathBuf| same_path(old, &path)) {
            entries.push(path);
        }
        bytes = next;
    }
    ensure!(
        bytes.is_empty(),
        "Unexpected data after recent file history"
    );
    Ok(entries)
}

fn write_entries(mut dest: impl Write, entries: &[PathBuf]) -> Result<()> {
    ensure!(entries.len() <= LIMIT, "Too many history entries");
    dest.write_all(MAGIC)?;
    dest.write_all(&[entries.len() as u8])?;
    for entry in entries {
        ensure!(valid_path(entry), "Invalid history path");
        let bytes = entry
            .to_str()
            .context("History path is not UTF-8")?
            .as_bytes();
        dest.write_all(&(bytes.len() as u32).to_le_bytes())?;
        dest.write_all(bytes)?;
    }
    Ok(())
}

fn load_entries(file: &Path) -> Result<Vec<PathBuf>> {
    let parent = file.parent().context("History path has no parent")?;
    match fs::symlink_metadata(parent) {
        Ok(m) => ensure!(m.is_dir(), "History directory is not a regular folder"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    }
    match fs::symlink_metadata(file) {
        Ok(m) => ensure!(m.is_file(), "History file is not a regular file"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    }
    let mut bytes = Vec::new();
    File::open(file)?
        .take(MAX_FILE_LEN as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_FILE_LEN,
        "Recent file history is too large"
    );
    decode(&bytes)
}

fn save_entries(file: &Path, entries: &[PathBuf]) -> Result<()> {
    let parent = file.parent().context("History path has no parent")?;
    fs::create_dir_all(parent)?;
    // Only replace a regular file that was recognized as our own state.
    // A preexisting symlink or corrupt file is neither followed nor rewritten.
    let existing = match fs::symlink_metadata(file) {
        Ok(_) => {
            load_entries(file)?;
            true
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    let mut temp = NamedTempFile::new_in(parent)?;
    write_entries(&mut temp, entries)?;
    temp.flush()?;
    if existing {
        temp.persist(file)
    } else {
        temp.persist_noclobber(file)
    }
    .context("Could not update the recent file history")?;
    Ok(())
}

fn is_missing(path: &Path) -> io::Result<bool> {
    match fs::metadata(path) {
        Ok(m) => Ok(!m.is_file()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

fn next_entries(old: &[PathBuf], chosen: Vec<PathBuf>) -> Vec<PathBuf> {
    // Only metadata is consulted, and at most twelve selected paths are
    // retained. Keep last selected/used paths first.
    let mut result = Vec::<PathBuf>::with_capacity(LIMIT);
    for path in chosen.into_iter().rev().filter_map(|p| absolute(p).ok()) {
        if valid_path(&path)
            && !result.iter().any(|old| same_path(old, &path))
            && matches!(is_missing(&path), Ok(false))
        {
            result.push(path);
            if result.len() == LIMIT {
                return result;
            }
        }
    }
    for path in old {
        if !result.iter().any(|entry| same_path(entry, path)) {
            result.push(path.clone());
            if result.len() == LIMIT {
                break;
            }
        }
    }
    result
}

enum Request {
    Record(Vec<PathBuf>),
    Open(PathBuf),
    Forget(PathBuf),
    Prune,
    Clear,
}

struct Snapshot {
    entries: Vec<PathBuf>,
    persistent: bool,
    notice: Option<&'static str>,
    opened: Option<std::result::Result<PathBuf, &'static str>>,
}

struct Store {
    file: Option<PathBuf>,
    entries: Vec<PathBuf>,
}

impl Store {
    fn load(mut file: Option<PathBuf>) -> Self {
        let entries = file.as_deref().map(load_entries).transpose();
        let entries = match entries {
            Ok(list) => list.unwrap_or_default(),
            Err(_) => {
                file = None;
                Vec::new()
            }
        };
        Self { file, entries }
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            entries: self.entries.clone(),
            persistent: self.file.is_some(),
            notice: None,
            opened: None,
        }
    }

    fn apply(&mut self, command: Request) -> Snapshot {
        let old = self.entries.clone();
        let mut opened = None;
        let mut notice = None;
        match command {
            Request::Record(files) => self.entries = next_entries(&self.entries, files),
            Request::Forget(file) => self.entries.retain(|entry| !same_path(entry, &file)),
            Request::Clear => {
                self.entries.clear();
                notice = Some("Recent files cleared. Documents were not changed.");
            }
            Request::Prune => {
                self.entries
                    .retain(|entry| !matches!(is_missing(entry), Ok(true)));
                notice = Some(if self.entries.len() == old.len() {
                    "No missing files found."
                } else {
                    "Removed missing files from the list."
                });
            }
            Request::Open(file) => {
                opened = Some(
                    if self.entries.iter().any(|entry| same_path(entry, &file)) {
                        match is_missing(&file) {
                            Ok(false) => Ok(file),
                            Ok(true) => {
                                self.entries.retain(|entry| !same_path(entry, &file));
                                Err("That file was moved or deleted, so it was removed from the list.")
                            }
                            Err(_) => {
                                Err("That file could not be accessed. The history entry was kept.")
                            }
                        }
                    } else {
                        Err("That file is no longer in the recent list.")
                    },
                );
            }
        }
        if self.entries != old {
            if let Some(file) = &self.file {
                if save_entries(file, &self.entries).is_err() {
                    self.file = None;
                    notice = Some("Could not update the saved history. Previous entries may return on restart.");
                }
            }
        }
        Snapshot {
            entries: self.entries.clone(),
            persistent: self.file.is_some(),
            notice,
            opened,
        }
    }
}

struct Worker {
    tx: SyncSender<Request>,
    rx: Receiver<Snapshot>,
}

#[derive(Default)]
pub(super) struct RecentFiles {
    worker: Option<Worker>,
    entries: Vec<PathBuf>,
    visible: bool,
    loading: bool,
    checking: bool,
    persistent: bool,
    notice: Option<&'static str>,
    issue: Option<&'static str>,
}

impl RecentFiles {
    pub(super) fn start(ctx: &egui::Context) -> Self {
        let ctx = ctx.clone();
        let (send, commands) = mpsc::sync_channel(32);
        let (events, recv) = mpsc::channel();
        let result = std::thread::Builder::new()
            .name("clerk-recent".into())
            .spawn(move || {
                let mut store = Store::load(state_file());
                if events.send(store.snapshot()).is_err() {
                    return;
                }
                ctx.request_repaint();
                while let Ok(command) = commands.recv() {
                    if events.send(store.apply(command)).is_err() {
                        break;
                    }
                    ctx.request_repaint();
                }
            });
        if result.is_ok() {
            Self {
                worker: Some(Worker { tx: send, rx: recv }),
                loading: true,
                ..Self::default()
            }
        } else {
            Self {
                issue: Some("Recent files are unavailable."),
                ..Self::default()
            }
        }
    }

    fn send(&mut self, command: Request) -> bool {
        let Some(worker) = &self.worker else {
            return false;
        };
        match worker.tx.try_send(command) {
            Ok(()) => {
                self.notice = None;
                self.issue = None;
                true
            }
            Err(TrySendError::Full(_)) => {
                self.issue = Some("Recent file history is busy. Try again in a moment.");
                false
            }
            Err(TrySendError::Disconnected(_)) => {
                self.issue = Some("Recent file history is unavailable.");
                false
            }
        }
    }

    pub(super) fn record(&mut self, files: Vec<PathBuf>) {
        if !files.is_empty() {
            self.send(Request::Record(files));
        }
    }

    pub(super) fn poll(&mut self, can_open: bool) -> Option<PathBuf> {
        let worker = self.worker.as_ref()?;
        let mut reopen = None;
        loop {
            match worker.rx.try_recv() {
                Ok(snapshot) => {
                    self.loading = false;
                    self.entries = snapshot.entries;
                    self.persistent = snapshot.persistent;
                    if let Some(notice) = snapshot.notice {
                        self.notice = Some(notice);
                    }
                    if let Some(opened) = snapshot.opened {
                        self.checking = false;
                        match opened {
                            Ok(file) if can_open => {
                                self.visible = false;
                                reopen = Some(file);
                            }
                            Ok(_) => self.issue = Some(
                                "Wait for the current job to finish before choosing a recent file.",
                            ),
                            Err(issue) => self.issue = Some(issue),
                        }
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.worker = None;
                    self.loading = false;
                    self.checking = false;
                    self.persistent = false;
                    self.issue = Some("Recent file history is unavailable.");
                    break;
                }
            }
        }
        reopen
    }

    pub(super) fn nav_button(&mut self, ui: &mut Ui) {
        // Test-created or intentionally uninitialized apps leave history off.
        if self.worker.is_none() && self.issue.is_none() {
            return;
        }
        let button = Button::new(
            RichText::new("Recent files")
                .size(14.0)
                .strong()
                .color(ACCENT),
        )
        .min_size(vec2(ui.available_width(), 31.0))
        .corner_radius(6)
        .fill(SHEET)
        .stroke(Stroke::new(1.0_f32, LINE))
        .shortcut_text(self.entries.len().to_string());
        if ui
            .add(button)
            .on_hover_text("Reuse an input selected on this device")
            .clicked()
        {
            self.visible = true;
        }
        ui.add_space(7.0);
    }

    pub(super) fn show(&mut self, ctx: &egui::Context, can_open: bool) {
        if !self.visible {
            return;
        }
        let mut visible = self.visible;
        let mut picked = None;
        egui::Window::new("Recent files")
            .id(egui::Id::new("recent-files"))
            .default_width(456.0)
            .default_pos(egui::pos2(235.0, 73.0))
            .collapsible(false)
            .open(&mut visible)
            .frame(Frame::window(&ctx.style()).fill(SHEET).stroke(Stroke::new(1.0_f32, LINE)))
            .show(ctx, |ui| {
                ui.label(RichText::new("Only file paths are kept on this device. Choosing a recent file does not run a tool.").color(MUTED));
                ui.add_space(8.0);
                if self.loading {
                    ui.horizontal(|ui| { ui.spinner(); ui.label("Loading recent files…"); });
                    return;
                }
                if !self.persistent {
                    ui.label(RichText::new("History is not being saved for later sessions.").small().color(MUTED));
                }
                if let Some(issue) = self.issue {
                    ui.label(RichText::new(issue).color(ERROR));
                }
                if let Some(notice) = self.notice {
                    ui.label(RichText::new(notice).color(MUTED));
                }
                if self.checking {
                    ui.horizontal(|ui| { ui.spinner(); ui.label("Checking this file…"); });
                }
                if self.entries.is_empty() {
                    ui.add_space(12.0);
                    ui.label(RichText::new("No recent files yet.").color(INK).strong());
                    ui.label(RichText::new("Choose or drop a source file to add it here.").color(MUTED));
                    ui.add_space(12.0);
                    return;
                }
                ui.add_space(5.0);
                ui.horizontal_wrapped(|ui| {
                    if ui.add_enabled(!self.checking, Button::new("Remove missing files")).clicked() {
                        picked = Some(Request::Prune);
                    }
                    if ui.add_enabled(!self.checking, Button::new("Clear list")).on_hover_text("Remove all paths from history, not the original files").clicked() {
                        picked = Some(Request::Clear);
                    }
                });
                ui.separator();
                ScrollArea::vertical().id_salt("recent-paths").max_height(300.0).show(ui, |ui| {
                    for (index, path) in self.entries.iter().enumerate() {
                        ui.push_id(index, |ui| {
                            ui.horizontal(|ui| {
                                let name = path.file_name().unwrap_or_default().to_string_lossy();
                                let directory = path.parent().map(|p| p.to_string_lossy()).unwrap_or_default();
                                let width = (ui.available_width() - 161.0).max(85.0);
                                ui.allocate_ui_with_layout(
                                    vec2(width, 38.0),
                                    Layout::top_down(Align::Min),
                                    |ui| {
                                        ui.add(Label::new(RichText::new(name).color(INK).strong()).truncate())
                                            .on_hover_text(path.to_string_lossy());
                                        ui.add(Label::new(RichText::new(directory).small().color(MUTED)).truncate());
                                    },
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui.add_enabled(can_open && !self.checking, Button::new(RichText::new("Use file").color(ACCENT))).clicked() {
                                        picked = Some(Request::Open(path.clone()));
                                    }
                                    if ui.add_enabled(!self.checking, Button::new("Forget")).on_hover_text("Remove only this path from history").clicked() {
                                        picked = Some(Request::Forget(path.clone()));
                                    }
                                });
                            });
                        });
                        ui.separator();
                    }
                });
            });
        self.visible = visible;
        if let Some(command) = picked {
            let opening = matches!(command, Request::Open(_));
            if self.send(command) && opening {
                self.checking = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_only_existing_inputs_and_caps_and_deduplicates_history() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut paths = Vec::new();
        for n in 0..20 {
            let file = temp.path().join(format!("letter {n}.pdf"));
            fs::write(&file, "document contents")?;
            paths.push(file);
        }
        let recent = next_entries(&[], paths.clone());
        assert_eq!(recent.len(), LIMIT);
        assert_eq!(recent[0], paths[19]);
        let recent = next_entries(
            &recent,
            vec![
                paths[11].clone(),
                paths[11].clone(),
                temp.path().join("missing.pdf"),
            ],
        );
        assert_eq!(recent[0], paths[11]);
        assert_eq!(recent.iter().filter(|p| **p == paths[11]).count(), 1);
        assert_eq!(recent.len(), LIMIT);
        assert_eq!(next_entries(&recent, vec![temp.path().to_owned()]), recent);
        Ok(())
    }

    #[test]
    fn atomic_storage_roundtrips_only_path_data_and_clear_keeps_original() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let state = temp.path().join("prefs").join(FILENAME);
        let file = temp.path().join("रसीद (original).pdf");
        fs::write(&file, "document-only sentinel")?;
        let mut store = Store::load(Some(state.clone()));
        assert!(!state.exists());
        assert_eq!(
            store.apply(Request::Record(vec![file.clone()])).entries,
            std::slice::from_ref(&file)
        );
        let saved = fs::read(&state)?;
        assert!(!saved
            .windows(b"document-only sentinel".len())
            .any(|p| p == b"document-only sentinel"));
        assert_eq!(
            Store::load(Some(state.clone())).entries,
            std::slice::from_ref(&file)
        );
        let opened = store.apply(Request::Open(file.clone()));
        assert_eq!(opened.opened, Some(Ok(file.clone())));
        assert!(store.apply(Request::Clear).entries.is_empty());
        assert!(load_entries(&state)?.is_empty());
        assert_eq!(fs::read(&file)?, b"document-only sentinel");
        Ok(())
    }

    #[test]
    fn missing_items_are_removed_without_opening_alternatives() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let state = temp.path().join(FILENAME);
        let existing = temp.path().join("exists.pdf");
        let stale = temp.path().join("stale.pdf");
        fs::write(&existing, "keep")?;
        fs::write(&stale, "moved")?;
        let mut store = Store::load(Some(state.clone()));
        store.apply(Request::Record(vec![existing.clone(), stale.clone()]));
        fs::rename(&stale, stale.with_file_name("new name.pdf"))?;
        let opened = store.apply(Request::Open(stale.clone()));
        assert!(matches!(opened.opened, Some(Err(_))));
        assert_eq!(opened.entries, std::slice::from_ref(&existing));
        load_entries(&state)?;
        fs::remove_file(&existing)?;
        assert!(store.apply(Request::Prune).entries.is_empty());
        assert!(load_entries(&state)?.is_empty());
        Ok(())
    }

    #[test]
    fn malformed_preferences_are_left_unchanged() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let state = temp.path().join(FILENAME);
        fs::write(&state, "a file we must not overwrite")?;
        assert!(load_entries(&state).is_err());
        assert!(save_entries(&state, &[]).is_err());
        assert_eq!(fs::read_to_string(&state)?, "a file we must not overwrite");
        let mut bytes = MAGIC.to_vec();
        bytes.push((LIMIT + 1) as u8);
        assert!(decode(&bytes).is_err());
        bytes.pop();
        bytes.push(1);
        bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode(&bytes).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn history_symlinks_are_never_followed_or_overwritten() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let real = temp.path().join("another-state-file");
        let alias = temp.path().join(FILENAME);
        save_entries(&real, &[])?;
        let original = fs::read(&real)?;
        std::os::unix::fs::symlink(&real, &alias)?;
        assert!(load_entries(&alias).is_err());
        assert!(save_entries(&alias, &[]).is_err());
        assert_eq!(fs::read(&real)?, original);
        assert!(fs::symlink_metadata(&alias)?.is_symlink());
        Ok(())
    }
}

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
    self, pos2, vec2, Align, Align2, Button, Color32, FontId, Frame, Label, Layout, Rect, RichText,
    ScrollArea, Sense, Stroke, StrokeKind, TextureHandle, Ui,
};
use tempfile::NamedTempFile;

use super::gui_theme::{HOVER, IVORY, SURFACE};
use super::{ACCENT, ERROR, INK, LINE, MUTED, SELECTED, SHEET};

const LIMIT: usize = 12;
const HOME_LIMIT: usize = 5;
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
    previews: Vec<(PathBuf, TextureHandle)>,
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
                    self.previews.retain(|(path, _)| {
                        self.entries
                            .iter()
                            .take(HOME_LIMIT)
                            .any(|file| same_path(file, path))
                    });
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

    /// Store a texture the editor already created for the first Original
    /// page of an explicitly opened PDF. Home never reads the file itself.
    pub(super) fn remember_page_preview(&mut self, path: &Path, image: &TextureHandle) {
        let Some(file) = self
            .entries
            .iter()
            .take(HOME_LIMIT)
            .find(|file| same_path(file, path))
        else {
            return;
        };
        if image.size().iter().any(|side| *side == 0 || *side > 1024) {
            return;
        }
        if let Some((_, previous)) = self
            .previews
            .iter_mut()
            .find(|(known, _)| same_path(known, file))
        {
            if previous.id() != image.id() {
                *previous = image.clone();
            }
        } else if self.previews.len() < HOME_LIMIT {
            self.previews.push((file.clone(), image.clone()));
        }
    }

    pub(super) fn open_history(&mut self) {
        self.visible = true;
    }

    pub(super) fn entry_count(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn folders(&self) -> Vec<PathBuf> {
        let mut folders: Vec<PathBuf> = Vec::new();
        for parent in self.entries.iter().filter_map(|file| file.parent()) {
            if !folders.iter().any(|old| same_path(old, parent)) {
                folders.push(parent.to_owned());
            }
        }
        folders
    }

    pub(super) fn home_section(&mut self, ui: &mut Ui, can_open: bool) {
        let mut selected = None;
        Frame::new()
            .fill(SURFACE)
            .stroke(Stroke::new(1.0_f32, LINE))
            .corner_radius(13)
            .inner_margin(14)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let (clock, _) = ui.allocate_exact_size(vec2(21.0, 21.0), Sense::hover());
                    let center = clock.center();
                    let pen = Stroke::new(1.5_f32, ACCENT);
                    ui.painter().circle_stroke(center, 8.0, pen);
                    ui.painter()
                        .line_segment([center - vec2(0.0, 4.5), center], pen);
                    ui.painter()
                        .line_segment([center, center + vec2(3.5, 1.5)], pen);
                    ui.label(RichText::new("Recent files").size(18.0).strong().color(INK));
                    if self.worker.is_some() && !self.entries.is_empty() {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add(Button::new("View all").frame(false))
                                .on_hover_text("Open and manage file history on this device")
                                .clicked()
                            {
                                self.visible = true;
                            }
                        });
                    }
                });
                ui.add_space(7.0);
                ui.separator();
                if self.loading || self.checking {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            RichText::new(if self.loading {
                                "Loading file history…"
                            } else {
                                "Checking this file…"
                            })
                            .small()
                            .color(MUTED),
                        );
                    });
                }
                if let Some(issue) = self.issue {
                    ui.label(RichText::new(issue).small().color(ERROR));
                }
                if self.entries.is_empty() {
                    if !self.loading && self.issue.is_none() {
                        ui.add_space(10.0);
                        ui.label(RichText::new("No recent files yet.").color(INK));
                        ui.label(
                            RichText::new("Open a local file to see it here.")
                                .small()
                                .color(MUTED),
                        );
                        ui.add_space(10.0);
                    }
                    return;
                }
                let ready = can_open && !self.checking && self.worker.is_some();
                ui.add_enabled_ui(ready, |ui| {
                    let width = ui.available_width();
                    let paths = &self.entries[..self.entries.len().min(HOME_LIMIT)];
                    for (n, path) in paths.iter().enumerate() {
                        if n != 0 {
                            ui.separator();
                        }
                        let thumbnail = self
                            .previews
                            .iter()
                            .find_map(|(file, image)| same_path(file, path).then_some(image));
                        ui.push_id(path, |ui| {
                            if recent_row(ui, path, thumbnail, width).clicked() {
                                selected = Some(path.clone());
                            }
                        });
                    }
                });
            });
        if let Some(path) = selected {
            self.request_open(path);
        }
    }

    fn request_open(&mut self, path: PathBuf) {
        if self.send(Request::Open(path)) {
            self.checking = true;
        }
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
            match command {
                Request::Open(path) => self.request_open(path),
                other => {
                    self.send(other);
                }
            }
        }
    }
}

fn recent_row(
    ui: &mut Ui,
    path: &Path,
    thumbnail: Option<&TextureHandle>,
    width: f32,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(width, 51.0), Sense::click());
    let file = path.file_name().unwrap_or_default().to_string_lossy();
    let folder = path
        .parent()
        .and_then(Path::file_name)
        .map(|p| p.to_string_lossy())
        .unwrap_or_else(|| "Root folder".into());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            ui.is_enabled(),
            format!("Open {file}"),
        )
    });
    if ui.is_rect_visible(rect) {
        let hovering = response.hovered();
        let focus = response.has_focus();
        let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
        if hovering || focus {
            painter.rect_filled(rect, 7, HOVER);
        }
        if focus {
            painter.rect_stroke(rect, 7, Stroke::new(1.5_f32, ACCENT), StrokeKind::Inside);
        }
        let cover = Rect::from_min_size(rect.min + vec2(5.0, 4.0), vec2(44.0, 43.0));
        painter.rect(
            cover,
            6,
            IVORY,
            Stroke::new(1.0_f32, LINE),
            StrokeKind::Inside,
        );
        if let Some(image) = thumbnail {
            let size = image.size_vec2();
            let fit = (34.0 / size.x).min(37.0 / size.y);
            let document = Rect::from_center_size(cover.center(), size * fit);
            painter.rect_filled(
                document.translate(vec2(1.0, 1.0)),
                1,
                Color32::from_black_alpha(20),
            );
            painter.image(
                image.id(),
                document,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
            painter.rect_stroke(document, 1, Stroke::new(1.0_f32, LINE), StrokeKind::Outside);
        } else {
            let doc = Rect::from_center_size(cover.center(), vec2(19.0, 25.0));
            painter.rect(
                doc,
                1,
                SURFACE,
                Stroke::new(1.0_f32, MUTED),
                StrokeKind::Inside,
            );
            for y in [7.0, 11.0, 15.0] {
                let p = doc.min + vec2(4.0, y);
                painter.line_segment([p, p + vec2(11.0, 0.0)], Stroke::new(1.0_f32, LINE));
            }
        }
        let x = rect.left() + 60.0;
        let text_width = (width - if width >= 260.0 { 125.0 } else { 84.0 }).max(22.0);
        for (dy, string, size, color) in [
            (7.0, file.into_owned(), 13.5, INK),
            (27.0, folder.into_owned(), 11.5, MUTED),
        ] {
            let mut layout = egui::text::LayoutJob::simple(
                string,
                FontId::proportional(size),
                color,
                text_width,
            );
            layout.wrap.max_rows = 1;
            layout.wrap.break_anywhere = true;
            painter.galley(pos2(x, rect.top() + dy), painter.layout_job(layout), color);
        }
        if width >= 260.0 {
            let kind: String = path
                .extension()
                .and_then(|ext| ext.to_str())
                .unwrap_or("file")
                .chars()
                .take(5)
                .collect::<String>()
                .to_ascii_uppercase();
            let badge =
                Rect::from_center_size(rect.right_center() - vec2(43.0, 0.0), vec2(36.0, 18.0));
            painter.rect_filled(badge, 4, SELECTED);
            painter.text(
                badge.center(),
                Align2::CENTER_CENTER,
                kind,
                FontId::proportional(9.5),
                ACCENT,
            );
        }
        let arrow = rect.right_center() - vec2(9.0, 0.0);
        painter.add(egui::Shape::line(
            vec![arrow - vec2(4.0, 4.0), arrow, arrow + vec2(-4.0, 4.0)],
            Stroke::new(1.4_f32, ACCENT),
        ));
    }
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Open this local file")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home_frame(
        ctx: &egui::Context,
        recent: &mut RecentFiles,
        input: egui::RawInput,
    ) -> egui::FullOutput {
        ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| recent.home_section(ui, true));
        })
    }

    #[test]
    fn home_history_shows_a_bounded_preview_and_uses_async_open() {
        let (requests_tx, requests_rx) = mpsc::sync_channel(1);
        let (snapshots_tx, snapshots_rx) = mpsc::channel();
        let mut recent = RecentFiles {
            worker: Some(Worker {
                tx: requests_tx,
                rx: snapshots_rx,
            }),
            persistent: true,
            ..RecentFiles::default()
        };
        let ctx = egui::Context::default();
        let default_input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                vec2(490.0, 600.0),
            )),
            ..Default::default()
        };
        let empty = home_frame(&ctx, &mut recent, default_input());
        assert!(empty.shapes.iter().any(|shape| matches!(&shape.shape,
            egui::Shape::Text(text) if text.galley.text() == "No recent files yet."
        )));

        recent.entries = (1..=7)
            .map(|n| PathBuf::from(format!("/private-parent/forms/input-{n}.pdf")))
            .collect();
        let preview = ctx.load_texture(
            "synthetic PDF preview",
            egui::ColorImage::new([12, 16], Color32::WHITE),
            egui::TextureOptions::LINEAR,
        );
        let first = recent.entries[0].clone();
        recent.remember_page_preview(&first, &preview);
        let sixth = recent.entries[5].clone();
        recent.remember_page_preview(&sixth, &preview);
        assert_eq!(recent.previews.len(), 1);

        let frame = home_frame(&ctx, &mut recent, default_input());
        assert!(
            frame.shapes.iter().any(|shape| matches!(&shape.shape,
                egui::Shape::Mesh(mesh) if mesh.texture_id == preview.id()
            )),
            "Home should display the existing editor texture"
        );
        let mut filenames = Vec::new();
        let mut cover_click = None;
        let mut shown_folders = 0;
        for shape in &frame.shapes {
            if let egui::Shape::Text(text) = &shape.shape {
                assert!(!text.galley.text().contains("private-parent"));
                match text.galley.text() {
                    "forms" => shown_folders += 1,
                    name if name.starts_with("input-") => {
                        if cover_click.is_none() {
                            cover_click = Some(pos2(
                                text.visual_bounding_rect().left() - 34.0,
                                text.visual_bounding_rect().center().y,
                            ));
                        }
                        filenames.push(name);
                    }
                    _ => {}
                }
            }
        }
        assert_eq!(
            filenames,
            [
                "input-1.pdf",
                "input-2.pdf",
                "input-3.pdf",
                "input-4.pdf",
                "input-5.pdf"
            ]
        );
        assert_eq!(shown_folders, HOME_LIMIT);
        let pos = cover_click.expect("A recent cover should be visible");
        let pointer = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let input = egui::RawInput {
            events: vec![
                egui::Event::PointerMoved(pos),
                pointer(true),
                pointer(false),
            ],
            ..default_input()
        };
        let _ = home_frame(&ctx, &mut recent, input);
        assert!(recent.checking);
        assert!(
            matches!(requests_rx.try_recv(), Ok(Request::Open(path)) if path == recent.entries[0])
        );
        assert!(recent.poll(true).is_none());
        snapshots_tx
            .send(Snapshot {
                entries: recent.entries.clone(),
                persistent: true,
                notice: None,
                opened: Some(Ok(recent.entries[0].clone())),
            })
            .unwrap();
        assert_eq!(recent.poll(true).as_ref(), recent.entries.first());
        assert!(!recent.checking);
        snapshots_tx
            .send(Snapshot {
                entries: Vec::new(),
                persistent: true,
                notice: None,
                opened: Some(Err("That file was removed.")),
            })
            .unwrap();
        assert!(recent.poll(true).is_none());
        assert!(
            recent.previews.is_empty(),
            "Cleared history must evict the preview"
        );
    }

    #[test]
    fn focused_document_row_activates_on_enter() {
        let ctx = egui::Context::default();
        let path = Path::new("/fake/form.pdf");
        let mut card = None;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                card = Some(recent_row(ui, path, None, 180.0).id);
            });
        });
        ctx.memory_mut(|mem| mem.request_focus(card.unwrap()));
        let event = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: Some(egui::Key::Enter),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let mut activated = false;
        let _ = ctx.run(
            egui::RawInput {
                events: vec![event],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let response = recent_row(ui, path, None, 180.0);
                    assert!(response.has_focus());
                    activated |= response.clicked();
                });
            },
        );
        assert!(activated);
    }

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

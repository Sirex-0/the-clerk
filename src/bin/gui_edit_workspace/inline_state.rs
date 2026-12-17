//! Staging a direct text edit is an in-memory operation. The parser and
//! exact-target writer run on workers, never from a widget callback.
use std::{
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
};

use anyhow::{ensure, Context, Result};
use eframe::egui::{self, pos2, Rect, Ui};
use the_clerk::text_edit::{self, PageRuns, TextTarget};

use super::{file_mark, inline_canvas, InlineJob, JobSuccess, SourceMark};

const MAX_HITS: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ViewKey {
    pub path: PathBuf,
    pub page: u32,
    pub ticket: u64,
    pub stamp: SourceMark,
    pub digest: [u8; 32],
    pub pixels: [usize; 2],
}

struct Catalog {
    hits: Vec<inline_canvas::Hit>,
    targets: Vec<TextTarget>,
}

struct Pending {
    key: ViewKey,
    rx: Receiver<Result<Catalog>>,
}

struct Staged {
    source: PathBuf,
    stamp: SourceMark,
    target: TextTarget,
    replacement: String,
}

#[derive(Default)]
pub(super) struct State {
    pub(super) selected: bool,
    pub(super) saving: bool,
    key: Option<ViewKey>,
    draft: Option<inline_canvas::Draft>,
    catalog: Option<Catalog>,
    pending: Option<Pending>,
    staged: Option<Staged>,
    pub(super) warning: Option<String>,
    pub(super) transition_notice: Option<&'static str>,
    pub(super) reveal_areas: bool,
}

impl State {
    pub(super) fn close_field(&mut self) {
        if self.draft.take().is_some() {
            self.transition_notice =
                Some("Unapplied typing was discarded when the document view changed.");
        }
    }

    pub(super) fn source_changed(&mut self) {
        self.key = None;
        self.transition_notice = None;
        self.close_field();
        self.catalog = None;
        self.reveal_areas = false;
        if self.staged.take().is_some() {
            self.transition_notice = Some("An unsaved edit from the previous PDF was discarded.");
        }
        self.warning = None;
    }

    pub(super) fn discard(&mut self) {
        self.staged = None;
        self.draft = None;
        self.warning = None;
        self.transition_notice = None;
    }

    pub(super) fn editor_text(&self) -> Option<&str> {
        self.draft
            .as_ref()
            .map(inline_canvas::Draft::text)
            .or_else(|| self.staged.as_ref().map(|edit| edit.replacement.as_str()))
    }

    pub(super) fn staged_page(&self) -> Option<u32> {
        self.staged.as_ref().map(|change| change.target.page)
    }

    pub(super) fn has_field(&self) -> bool {
        self.draft.is_some()
    }

    pub(super) fn loading(&self) -> bool {
        self.key.is_some() && self.pending.is_some()
    }

    pub(super) fn no_targets(&self) -> bool {
        self.catalog
            .as_ref()
            .is_some_and(|page| page.hits.is_empty())
    }

    pub(super) fn has_targets(&self) -> bool {
        self.catalog
            .as_ref()
            .is_some_and(|page| !page.hits.is_empty())
    }

    pub(super) fn update(&mut self, key: Option<ViewKey>, ctx: &egui::Context) {
        if self.key != key {
            self.close_field();
            self.catalog = None;
            self.warning = None;
            if let Some(view) = &key {
                if self.staged.as_ref().is_some_and(|edit| {
                    edit.source != view.path
                        || edit.stamp != view.stamp
                        || edit.target.document_sha256 != view.digest
                }) {
                    self.staged = None;
                    self.warning = Some("The source changed. The old draft was discarded.".into());
                }
            }
            self.key = key;
        }

        let mut wait = false;
        if let Some(pending) = &self.pending {
            let result = match pending.rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Disconnected) => {
                    Some(Err(anyhow::anyhow!("Text detection stopped unexpectedly.")))
                }
                Err(TryRecvError::Empty) => None,
            };
            if let Some(result) = result {
                if self.key.as_ref() == Some(&pending.key) {
                    match result {
                        Ok(catalog) => self.catalog = Some(catalog),
                        Err(error) => {
                            self.catalog = Some(Catalog {
                                hits: Vec::new(),
                                targets: Vec::new(),
                            });
                            self.warning = Some(format!("{error:#}"));
                        }
                    }
                }
                self.pending = None;
            } else {
                wait = true;
            }
        }
        if wait || self.catalog.is_some() {
            return;
        }
        let Some(key) = self.key.clone() else { return };
        let worker_key = key.clone();
        let (sender, rx) = mpsc::channel();
        let ctx = ctx.clone();
        match std::thread::Builder::new()
            .name("clerk-inline-targets".into())
            .spawn(move || {
                let result = catalog(&worker_key);
                let _ = sender.send(result);
                ctx.request_repaint();
            }) {
            Ok(_) => self.pending = Some(Pending { key, rx }),
            Err(error) => {
                self.catalog = Some(Catalog {
                    hits: Vec::new(),
                    targets: Vec::new(),
                });
                self.warning = Some(format!("Could not start text detection: {error}"));
            }
        }
    }

    /// Returns true only when a changed value was staged or discarded, not
    /// when a selection or edit field was opened.
    pub(super) fn canvas(&mut self, ui: &mut Ui, page: Rect) -> bool {
        let (Some(key), Some(catalog)) = (&self.key, &self.catalog) else {
            return false;
        };
        let response = ui
            .push_id(("direct-edit", key.ticket, key.page), |ui| {
                if let Some(staged) = &self.staged {
                    // One pending exact replacement per save. Only that run may
                    // be edited again until it is saved or explicitly discarded.
                    let (hit, _) = catalog
                        .hits
                        .iter()
                        .zip(&catalog.targets)
                        .find(|(_, target)| same_target(target, &staged.target))?;
                    let hit = inline_canvas::Hit {
                        index: hit.index,
                        bounds: hit.bounds,
                        text: staged.replacement.clone(),
                        staged: true,
                    };
                    inline_canvas::show(
                        ui,
                        page,
                        std::slice::from_ref(&hit),
                        &mut self.draft,
                        self.reveal_areas,
                    )
                } else {
                    inline_canvas::show(ui, page, &catalog.hits, &mut self.draft, self.reveal_areas)
                }
            })
            .inner;
        let Some(inline_canvas::CanvasEvent::Staged { index, replacement }) = response else {
            return false;
        };
        let Some(target) = catalog.targets.get(index) else {
            return false;
        };
        if replacement.chars().take(257).count() > 256 || replacement.chars().any(char::is_control)
        {
            self.warning = Some(
                "Use at most 256 characters, without line breaks or control characters.".into(),
            );
            return false;
        }
        self.warning = None;
        self.transition_notice = None;
        if replacement == target.original {
            return self.staged.take().is_some();
        }
        self.staged = Some(Staged {
            source: key.path.clone(),
            stamp: key.stamp,
            target: target.clone(),
            replacement,
        });
        true
    }

    pub(super) fn job(&self, source: &Path, output: &Path) -> Result<InlineJob> {
        ensure!(
            self.selected && !self.saving && self.draft.is_none(),
            "Apply or cancel the in-page draft before saving."
        );
        let edit = self
            .staged
            .as_ref()
            .context("Change a supported text run on the page first.")?;
        ensure!(
            edit.source == source,
            "The selected text belongs to a different document."
        );
        let source = source.to_owned();
        let output = output.to_owned();
        let stamp = edit.stamp;
        let target = edit.target.clone();
        let replacement = edit.replacement.clone();
        Ok(Box::new(move || {
            ensure!(
                file_mark(&source)? == stamp,
                "The PDF changed. Refresh and select the text again."
            );
            text_edit::replace_text_at(&source, &output, &target, &replacement)?;
            Ok(JobSuccess {
                note: Some("One text run changed in the saved copy.".into()),
            })
        }))
    }
}

fn same_target(a: &TextTarget, b: &TextTarget) -> bool {
    a.page == b.page
        && a.stream_id == b.stream_id
        && a.operand_offset == b.operand_offset
        && a.document_sha256 == b.document_sha256
        && a.original == b.original
}

fn catalog(key: &ViewKey) -> Result<Catalog> {
    ensure!(
        file_mark(&key.path)? == key.stamp,
        "The PDF changed. Refresh the preview before editing."
    );
    let runs = text_edit::page_text_runs(&key.path, key.page)?;
    ensure!(
        runs.runs
            .iter()
            .all(|run| run.target.document_sha256 == key.digest),
        "The detected text does not belong to this preview. Refresh the page."
    );
    ensure!(
        file_mark(&key.path)? == key.stamp,
        "The PDF changed while detecting text. Refresh the preview."
    );
    normalize(runs, key.pixels)
}

fn normalize(page: PageRuns, pixels: [usize; 2]) -> Result<Catalog> {
    let PageRuns {
        width,
        height,
        runs,
    } = page;
    ensure!(
        width.is_finite()
            && height.is_finite()
            && width > 0.0
            && height > 0.0
            && pixels[0] > 0
            && pixels[1] > 0,
        "Cannot align text to this page preview."
    );
    let ratio = (pixels[0] as f64 / pixels[1] as f64) / (width / height);
    ensure!(
        (0.98..=1.02).contains(&ratio),
        "This page's geometry does not match its preview."
    );
    let mut result = Catalog {
        hits: Vec::new(),
        targets: Vec::new(),
    };
    for run in runs.into_iter().take(MAX_HITS) {
        let [l, t, r, b] = run.bounds;
        if !run.bounds.iter().all(|n| n.is_finite())
            || l < 0.0
            || t < 0.0
            || r > width
            || b > height
            || l >= r
            || t >= b
            || run.target.original.is_empty()
            || run.target.original.chars().any(char::is_control)
        {
            continue;
        }
        let bounds = Rect::from_min_max(
            pos2((l / width) as f32, (t / height) as f32),
            pos2((r / width) as f32, (b / height) as f32),
        );
        result.hits.push(inline_canvas::Hit {
            index: result.targets.len(),
            bounds,
            text: run.target.original.clone(),
            staged: false,
        });
        result.targets.push(run.target);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{vec2, Event, Modifiers, PointerButton, RawInput};
    use sha2::{Digest, Sha256};

    fn frame(ctx: &egui::Context, state: &mut State, page: Rect, events: Vec<Event>) {
        let _ = ctx.run(
            RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 1000.0))),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    state.canvas(ui, page);
                });
            },
        );
    }

    fn key(key: egui::Key, modifiers: Modifiers, pressed: bool) -> Event {
        Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn click_only_is_read_only_and_save_changes_only_the_selected_text() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let html = dir.path().join("fixture.html");
        let input = dir.path().join("fixture.pdf");
        let output = dir.path().join("new copy.pdf");
        std::fs::write(&html, "<p>Identical text</p><p>Identical text</p>")?;
        the_clerk::html::html_to_pdf(&html, &input)?;
        let original = std::fs::read(&input)?;
        let view = ViewKey {
            path: input.clone(),
            page: 1,
            ticket: 0,
            stamp: file_mark(&input)?,
            digest: Sha256::digest(&original).into(),
            pixels: [595, 842],
        };
        let invalid_view = ViewKey {
            digest: [0; 32],
            ..view.clone()
        };
        assert!(
            catalog(&invalid_view).is_err(),
            "byte identity must bind text to the preview"
        );
        let catalog = catalog(&view)?;
        assert_eq!(catalog.targets.len(), 2);
        let page = Rect::from_min_size(pos2(40.0, 28.0), vec2(595.0, 842.0));
        let hit = catalog.hits[0].bounds.center();
        let pointer_pos = pos2(
            page.left() + hit.x * page.width(),
            page.top() + hit.y * page.height(),
        );
        let mut state = State {
            selected: true,
            key: Some(view),
            catalog: Some(catalog),
            ..State::default()
        };
        let ctx = egui::Context::default();
        frame(&ctx, &mut state, page, vec![]);
        let pointer = |pressed| Event::PointerButton {
            pos: pointer_pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        frame(
            &ctx,
            &mut state,
            page,
            vec![Event::PointerMoved(pointer_pos), pointer(true)],
        );
        frame(&ctx, &mut state, page, vec![pointer(false)]);
        assert!(state.has_field(), "click should select a text run");
        assert!(state.staged_page().is_none());
        assert!(state.job(&input, &output).is_err());
        assert!(!output.exists());
        assert_eq!(std::fs::read(&input)?, original);

        let command = Modifiers {
            command: true,
            ctrl: !cfg!(target_os = "macos"),
            mac_cmd: cfg!(target_os = "macos"),
            ..Modifiers::NONE
        };
        frame(
            &ctx,
            &mut state,
            page,
            vec![
                key(egui::Key::A, command, true),
                key(egui::Key::A, command, false),
                Event::Text("Changed text".into()),
            ],
        );
        frame(
            &ctx,
            &mut state,
            page,
            vec![key(egui::Key::Enter, Modifiers::NONE, true)],
        );
        assert_eq!(state.staged_page(), Some(1));
        assert!(!output.exists(), "applying only stages the text change");
        assert_eq!(state.staged.as_ref().unwrap().replacement, "Changed text");
        let error = state.job(&input, &output)?()
            .err()
            .context("Wider text must not be saved")?;
        assert!(error.to_string().contains("too wide"), "{error}");
        assert_eq!(state.staged_page(), Some(1));
        assert!(!output.exists(), "width rejection cannot publish a file");

        frame(
            &ctx,
            &mut state,
            page,
            vec![key(egui::Key::Enter, Modifiers::NONE, false)],
        );
        // One neutral redraw removes the old TextEdit's pointer registration
        // before clicking the visible staged overlay (normal UI event order).
        frame(
            &ctx,
            &mut state,
            page,
            vec![Event::PointerMoved(pointer_pos), pointer(true)],
        );
        frame(&ctx, &mut state, page, vec![pointer(false)]);
        assert!(state.has_field());
        frame(
            &ctx,
            &mut state,
            page,
            vec![
                key(egui::Key::A, command, true),
                key(egui::Key::A, command, false),
                Event::Text("Done".into()),
            ],
        );
        frame(
            &ctx,
            &mut state,
            page,
            vec![key(egui::Key::Enter, Modifiers::NONE, true)],
        );
        assert_eq!(state.staged.as_ref().unwrap().replacement, "Done");
        state.job(&input, &output)?()?;
        let text = lopdf::Document::load(&output)?.extract_text(&[1])?;
        assert_eq!(text.matches("Done").count(), 1, "{text:?}");
        assert_eq!(text.matches("Identical text").count(), 1, "{text:?}");
        let saved = std::fs::read(&output)?;
        assert!(state.job(&input, &output)?().is_err());
        assert_eq!(std::fs::read(&output)?, saved);
        assert_eq!(std::fs::read(&input)?, original);
        Ok(())
    }
}

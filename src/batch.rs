//! Serial, local batch processing. Each item writes an isolated result before
//! it can publish, so a failed or cancelled conversion cannot replace a file.
use std::{
    collections::HashSet,
    fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{ensure, Context, Result};
use tempfile::{Builder, TempPath};

pub type CancelToken = AtomicBool;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchItem {
    pub input: PathBuf,
    /// A single file name, not a path. Its extension is passed to the operation.
    pub output_name: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchStatus {
    Started,
    Succeeded(PathBuf),
    Failed(String),
    /// No file was published for this item. It may not have started.
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchProgress {
    /// Zero-based item index in the supplied list.
    pub index: usize,
    pub total: usize,
    pub item: BatchItem,
    pub status: BatchStatus,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BatchSummary {
    pub succeeded: usize,
    pub failed: usize,
    pub cancelled: usize,
}

fn portable_filename(path: &Path) -> Result<&str> {
    let mut components = path.components();
    ensure!(
        matches!(components.next(), Some(Component::Normal(name)) if name == path.as_os_str())
            && components.next().is_none(),
        "Output must be a single filename: {}",
        path.display()
    );
    let name = path
        .to_str()
        .context("Output filename must be valid UTF-8")?;
    ensure!(
        !name.ends_with([' ', '.'])
            && !name.chars().any(|ch| ch.is_control()
                || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')),
        "Invalid output filename: {name}"
    );
    // Device names can resolve outside the selected folder on Windows,
    // even if followed by an extension.
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    let device = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|p| {
        stem.strip_prefix(*p).is_some_and(|s| {
            matches!(
                s,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    });
    ensure!(!device, "Reserved output filename: {name}");
    Ok(name)
}

/// Runs one file conversion at a time. The operation must produce a single
/// regular file at the provided, initially nonexistent path. That staging
/// path has the requested filename and sits inside the selected output dir.
/// The operation should not write elsewhere.
///
/// Set `cancel` to true from another thread, or from the progress callback.
/// Cancellation does not forcibly interrupt the active operation. Its staged
/// result is discarded if cancellation is observed before final publication.
/// Earlier outputs remain intact, and pending items never start. Existing
/// files and files that appear while a conversion is running are never
/// overwritten. Configuration errors return before any output is produced.
pub fn run_batch(
    tasks: &[BatchItem],
    output_dir: &Path,
    cancel: &CancelToken,
    mut operation: impl FnMut(&Path, &Path) -> Result<()>,
    mut on_progress: impl FnMut(BatchProgress),
) -> Result<BatchSummary> {
    ensure!(!tasks.is_empty(), "Select one or more input files");
    ensure!(output_dir.is_dir(), "Choose an existing output folder");
    let output_dir = fs::canonicalize(output_dir).context("Could not resolve the output folder")?;
    let mut names = HashSet::new();
    for task in tasks {
        let name = portable_filename(&task.output_name)?;
        // Also reject obvious case-only duplicates on Linux so the batch has
        // consistent naming behavior across common filesystems.
        ensure!(
            names.insert(name.to_lowercase()),
            "Duplicate output filename: {name}"
        );
    }

    let mut summary = BatchSummary::default();
    for (index, task) in tasks.iter().enumerate() {
        let mut emit = |status| {
            on_progress(BatchProgress {
                index,
                total: tasks.len(),
                item: task.clone(),
                status,
            })
        };
        let status = if summary.cancelled > 0 || cancel.load(Ordering::Acquire) {
            summary.cancelled += 1;
            BatchStatus::Cancelled
        } else {
            emit(BatchStatus::Started);
            match run_one(task, &output_dir, cancel, &mut operation) {
                Ok(Some(path)) => {
                    summary.succeeded += 1;
                    BatchStatus::Succeeded(path)
                }
                Ok(None) => {
                    summary.cancelled += 1;
                    BatchStatus::Cancelled
                }
                Err(error) => {
                    summary.failed += 1;
                    BatchStatus::Failed(format!("{error:#}"))
                }
            }
        };
        emit(status);
    }
    Ok(summary)
}

fn run_one(
    item: &BatchItem,
    dir: &Path,
    cancel: &CancelToken,
    operation: &mut impl FnMut(&Path, &Path) -> Result<()>,
) -> Result<Option<PathBuf>> {
    if cancel.load(Ordering::Acquire) {
        return Ok(None);
    }
    ensure!(
        item.input.is_file(),
        "Input is not a file: {}",
        item.input.display()
    );
    let destination = dir.join(&item.output_name);
    match fs::symlink_metadata(&destination) {
        Ok(_) => anyhow::bail!("Output already exists: {}", destination.display()),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("Could not check the selected output file"),
    };
    let stage = Builder::new()
        .prefix(".clerk-batch-")
        .tempdir_in(dir)
        .context("Could not create a staging folder inside the selected folder")?;
    let file = stage.path().join(&item.output_name);
    if cancel.load(Ordering::Acquire) {
        return Ok(None);
    }
    let result = operation(&item.input, &file);
    if cancel.load(Ordering::Acquire) {
        return Ok(None);
    }
    result?;
    let metadata =
        fs::symlink_metadata(&file).context("The operation did not create its staged file")?;
    ensure!(
        metadata.is_file(),
        "The operation must produce one regular file"
    );
    let file = TempPath::try_from_path(file)?;
    if cancel.load(Ordering::Acquire) {
        return Ok(None);
    }
    // An output that won the final publish before cancellation remains
    // complete. No cleanup path removes or changes a published file.
    file.persist_noclobber(&destination).with_context(|| {
        format!(
            "Could not save {} without overwriting an existing file",
            destination.display()
        )
    })?;
    Ok(Some(destination))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};

    fn fixture(n: usize) -> (tempfile::TempDir, Vec<BatchItem>) {
        let temp = tempfile::tempdir().unwrap();
        let tasks = (1..=n)
            .map(|i| {
                let path = temp.path().join(format!("source-{i}.png"));
                fs::write(&path, format!("content {i}")).unwrap();
                BatchItem {
                    input: path,
                    output_name: format!("result-{i}.png").into(),
                }
            })
            .collect();
        (temp, tasks)
    }

    fn finished_names(dir: &Path) -> Vec<String> {
        let mut files: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        files.sort();
        files
    }

    #[test]
    fn cancellation_before_first_item_never_calls_the_operation() {
        let (temp, jobs) = fixture(2);
        let cancel = CancelToken::new(true);
        let mut events = Vec::new();
        let summary = run_batch(
            &jobs,
            temp.path(),
            &cancel,
            |_, _| unreachable!("a cancelled job must not start"),
            |event| events.push(event),
        )
        .unwrap();
        assert_eq!(
            summary,
            BatchSummary {
                succeeded: 0,
                failed: 0,
                cancelled: 2
            }
        );
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|e| e.status == BatchStatus::Cancelled));
        assert_eq!(events[1].index, 1);
        assert_eq!(events[1].total, 2);
        assert_eq!(
            finished_names(temp.path()),
            ["source-1.png", "source-2.png"]
        );
    }

    #[test]
    fn cancelling_while_the_worker_runs_discards_only_current_and_pending() {
        let (temp, jobs) = fixture(3);
        let cancel = CancelToken::new(false);
        let summary = std::thread::scope(|scope| {
            let (working_tx, working_rx) = mpsc::sync_channel(0);
            let (release_tx, release_rx) = mpsc::sync_channel(0);
            let (temp, jobs, cancel) = (&temp, &jobs, &cancel);
            let worker = scope.spawn(move || {
                // FnMut progress callbacks and operation share no GUI state:
                // the only cross-thread action is cancellation.
                run_batch(
                    jobs,
                    temp.path(),
                    cancel,
                    |input, staged| {
                        assert!(!staged.exists());
                        assert_eq!(staged.extension(), Some("png".as_ref()));
                        assert_eq!(
                            staged.parent().unwrap().parent(),
                            Some(temp.path().canonicalize().unwrap().as_path())
                        );
                        fs::copy(input, staged)?;
                        if input.ends_with("source-2.png") {
                            working_tx.send(()).unwrap();
                            release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                        }
                        assert!(!input.ends_with("source-3.png"));
                        Ok(())
                    },
                    |_| {},
                )
                .unwrap()
            });
            working_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            assert!(temp.path().join("result-1.png").exists());
            assert!(!temp.path().join("result-2.png").exists());
            cancel.store(true, Ordering::Release);
            release_tx.send(()).unwrap();
            worker.join().unwrap()
        });
        assert_eq!(
            summary,
            BatchSummary {
                succeeded: 1,
                failed: 0,
                cancelled: 2
            }
        );
        assert_eq!(
            finished_names(temp.path()),
            [
                "result-1.png",
                "source-1.png",
                "source-2.png",
                "source-3.png"
            ]
        );
    }

    #[test]
    fn cancellation_from_progress_prevents_even_the_current_operation() {
        let (temp, jobs) = fixture(2);
        let cancel = CancelToken::new(false);
        let mut events = Vec::new();
        let summary = run_batch(
            &jobs,
            temp.path(),
            &cancel,
            |_, _| unreachable!("cancelled at Started"),
            |event| {
                if event.status == BatchStatus::Started {
                    cancel.store(true, Ordering::Release);
                } else {
                    // Once observed, cancellation cannot be undone within
                    // this batch even by a callback resetting its token.
                    cancel.store(false, Ordering::Release);
                }
                events.push(event.status);
            },
        )
        .unwrap();
        assert_eq!(summary.cancelled, 2);
        assert_eq!(
            events,
            [
                BatchStatus::Started,
                BatchStatus::Cancelled,
                BatchStatus::Cancelled
            ]
        );
    }

    #[test]
    fn duplicate_and_traversal_names_fail_before_any_work() {
        assert!(portable_filename(Path::new("A PDF (review).pdf")).is_ok());
        assert!(portable_filename(Path::new("ग्रंथ.png")).is_ok());
        for bad in [
            "",
            ".",
            "..",
            "../escaped.pdf",
            "folder/report.pdf",
            "/tmp/out.pdf",
            "report.pdf/",
            "folder\\report.pdf",
            "C:payload.pdf",
            "out.pdf:alternate",
            "LPT².pdf",
            "nuL.png",
            "AUX .jpg",
            "result. ",
            "contain\ncontrol.pdf",
        ] {
            assert!(portable_filename(Path::new(bad)).is_err(), "{bad:?}");
        }

        let (temp, mut jobs) = fixture(2);
        jobs[0].output_name = "Same.png".into();
        jobs[1].output_name = "same.PNG".into();
        let err = run_batch(
            &jobs,
            temp.path(),
            &CancelToken::default(),
            |_, _| unreachable!("invalid config must not start"),
            |_| unreachable!("invalid config must not emit progress"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("Duplicate output filename"));
        assert_eq!(
            finished_names(temp.path()),
            ["source-1.png", "source-2.png"]
        );
    }

    #[test]
    fn preexisting_and_racing_output_are_preserved_and_partial_work_cleaned() {
        let (temp, jobs) = fixture(4);
        fs::write(temp.path().join("result-1.png"), "keep existing").unwrap();
        let mut events = Vec::new();
        let summary = run_batch(
            &jobs,
            temp.path(),
            &CancelToken::default(),
            |input, staged| {
                assert!(!input.ends_with("source-1.png"));
                fs::copy(input, staged)?;
                if input.ends_with("source-2.png") {
                    anyhow::bail!("conversion damaged")
                }
                if input.ends_with("source-3.png") {
                    fs::write(temp.path().join("result-3.png"), "won race")?;
                }
                Ok(())
            },
            |event| events.push(event.status),
        )
        .unwrap();
        assert_eq!(
            summary,
            BatchSummary {
                succeeded: 1,
                failed: 3,
                cancelled: 0
            }
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, BatchStatus::Started))
                .count(),
            4
        );
        assert!(
            matches!(&events[3], BatchStatus::Failed(error) if error.contains("conversion damaged"))
        );
        for (name, expect) in [
            ("result-1.png", "keep existing"),
            ("result-3.png", "won race"),
            ("result-4.png", "content 4"),
        ] {
            assert_eq!(fs::read_to_string(temp.path().join(name)).unwrap(), expect);
        }
        assert!(!temp.path().join("result-2.png").exists());
        assert!(!finished_names(temp.path())
            .iter()
            .any(|name| name.starts_with(".clerk-batch-")));
    }

    #[cfg(unix)]
    #[test]
    fn never_publishes_a_symlink_returned_by_an_operation() {
        let (temp, jobs) = fixture(1);
        let summary = run_batch(
            &jobs,
            temp.path(),
            &CancelToken::default(),
            |input, staged| {
                std::os::unix::fs::symlink(input, staged)?;
                Ok(())
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(summary.failed, 1);
        assert_eq!(finished_names(temp.path()), ["source-1.png"]);
    }
}

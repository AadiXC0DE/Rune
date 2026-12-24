//! Putting files back: `/undo`, `/redo` and `/diff`, from the snapshots of a git
//! work tree or from what each file held before its first change.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::Paths;
use rune_term::transcript::Entry;

use super::prefix::{PendingUpdate, queue};
use super::screen::{LockedSink, flush_lines};
use super::{SessionHost, lock_value};
use crate::checkpoint::RestoreAsk;
use crate::session_log::Recorder;

/// What `/undo` can put back.
#[derive(Default)]
pub(super) struct Undo {
    /// The bytes each file held before this session first wrote to it, for
    /// `/undo`.
    ///
    /// Keyed by path and written once per file, so the entry is the state
    /// before the session's first change rather than before its latest: putting
    /// a file back to where a chain of edits began is what a single undo
    /// command can honestly do. A file the session created is held as absent,
    /// so undoing removes it.
    pub(super) before: Mutex<BTreeMap<Utf8PathBuf, Option<Vec<u8>>>>,
    /// Workspace snapshots at turn boundaries, when the workspace is a git work tree.
    pub(super) checkpoints: Option<crate::checkpoint::Checkpoints>,
    /// Turn whose start snapshot a changing tool call already waited for.
    pub(super) waited: std::sync::atomic::AtomicU64,
    /// Lines the checkpoint worker asked to show, not yet in the transcript.
    notices: Arc<Mutex<Vec<String>>>,
    /// Where edit pre-images are kept on disk when checkpoints are on but the
    /// workspace has no git repository.
    pub(super) preimage_dir: Mutex<Option<Utf8PathBuf>>,
    /// Pre-images written to `preimage_dir` so far.
    pub(super) preimage_count: std::sync::atomic::AtomicUsize,
    /// Whether the session said command changes cannot be undone here.
    command_notice_shown: std::sync::atomic::AtomicBool,
}

impl Undo {
    /// Snapshots when there are `checkpoints`; otherwise what each file held,
    /// kept in `preimage_dir` too when there is one.
    pub(super) fn new(
        checkpoints: Option<crate::checkpoint::Checkpoints>,
        notices: Arc<Mutex<Vec<String>>>,
        preimage_dir: Option<Utf8PathBuf>,
        before: BTreeMap<Utf8PathBuf, Option<Vec<u8>>>,
        preimage_count: usize,
    ) -> Self {
        Self {
            before: Mutex::new(before),
            checkpoints,
            notices,
            preimage_dir: Mutex::new(preimage_dir),
            preimage_count: std::sync::atomic::AtomicUsize::new(preimage_count),
            ..Self::default()
        }
    }
}

impl SessionHost {
    /// Remembers a file's contents before this session changes it.
    ///
    /// Only the first capture for a path is kept, so an undo returns the file
    /// to the state it was in before the session touched it rather than to some
    /// intermediate state that only makes sense in the middle of a chain.
    pub(super) fn remember(&self, path: &Utf8Path) {
        let mut undo = self
            .undo
            .before
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if undo.contains_key(path) {
            return;
        }
        // A file that is absent or unreadable is recorded as absent, so undoing
        // a creation removes the file and an unreadable file is not silently
        // reported as restored.
        let before = std::fs::read(path).ok();
        if let Some(dir) = lock_value(&self.undo.preimage_dir).as_deref() {
            let number = self
                .undo
                .preimage_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1);
            if let Err(err) = persist_preimage(dir, number, path, before.as_deref()) {
                self.checkpoint_notice(format!(
                    "the undo record for {path} was not saved: {}",
                    err.message()
                ));
            }
        }
        undo.insert(path.to_owned(), before);
    }

    /// Says once, before the first command runs, that changes made by commands
    /// cannot be undone in a session without a repository. Returns whether it
    /// was said now.
    pub(super) fn note_command_without_repository(&self) -> bool {
        if lock_value(&self.undo.preimage_dir).is_none()
            || self
                .undo
                .command_notice_shown
                .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return false;
        }
        self.checkpoint_notice(NO_REPOSITORY_NOTICE.to_owned());
        true
    }

    /// Undoes or redoes through the session's checkpoints, or previews an undo.
    ///
    /// None when the session has no checkpoints, so the per-file record is used.
    pub(super) fn checkpoint_restore(&self, ask: RestoreAsk, dry_run: bool) -> Option<Vec<String>> {
        let checkpoints = self.undo.checkpoints.as_ref()?;
        let (lines, update) = crate::checkpoint::undo_or_redo(checkpoints, ask, dry_run);
        if let Some(update) = update {
            queue(&self.prefix.updates, PendingUpdate::files(update));
        }
        Some(lines)
    }

    /// Waits until the checkpoints asked for are recorded, before another
    /// session's log takes the place of this one's.
    pub(super) fn settle_checkpoints(&self) {
        if let Some(checkpoints) = &self.undo.checkpoints {
            checkpoints.settle();
        }
    }

    /// Restores the workspace to its state before `turn`, or lists what that would change.
    pub(super) fn restore_before_turn(
        &self,
        turn: u64,
        dry_run: bool,
        force: bool,
    ) -> Result<crate::checkpoint::RestoreReport> {
        use crate::checkpoint::{RestoreReport, RestoreRequest};
        let Some(checkpoints) = &self.undo.checkpoints else {
            return Err(RuneError::new(
                ErrorCode::Unsupported,
                "this session has no checkpoints to restore",
            ));
        };
        let outcome = checkpoints.restore(
            |timeline| {
                let start = timeline
                    .before_turn(turn)
                    .ok_or_else(|| no_checkpoint(turn))?;
                Ok(Some(RestoreRequest {
                    turn,
                    target: start.tree,
                    direction: rune_session::event::RestoreDirection::Turn,
                    by_id: false,
                }))
            },
            force,
            dry_run,
        )?;
        let Some((_, report)) = outcome else {
            return Err(no_checkpoint(turn));
        };
        if !dry_run && matches!(report, RestoreReport::Done(_)) {
            let line = format!("Files were restored to their state before turn {turn}.");
            queue(&self.prefix.updates, PendingUpdate::files(line));
        }
        Ok(report)
    }

    /// Returns whether anything is available to undo.
    fn can_undo(&self) -> bool {
        !self
            .undo
            .before
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    /// Describes the current-to-original changes without consuming undo records.
    pub(super) fn preview_undo(&self) -> Vec<String> {
        let undo = self
            .undo
            .before
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if undo.is_empty() {
            return vec!["nothing to undo: this session has not changed any file".to_owned()];
        }
        let mut lines = vec!["undo preview (files and mutation journal unchanged)".to_owned()];
        for (path, original) in undo.iter() {
            let current = match preview_snapshot(path) {
                Ok(bytes) => bytes,
                Err(err) => {
                    lines.push(format!("`{path}` could not be previewed: {err}"));
                    continue;
                }
            };
            lines.push(format!(
                "would {} {path}",
                if original.is_some() {
                    "restore"
                } else {
                    "remove"
                }
            ));
            lines.extend(undo_diff(path, current.as_deref(), original.as_deref()));
        }
        lines
    }

    /// Puts every changed file back and forgets the record.
    ///
    /// Returns one line per file, describing what was done, or a failure
    /// naming the file that could not be restored. Files are restored before
    /// the record is cleared, so a failure leaves the rest still undoable.
    fn undo(&self) -> Result<Vec<String>> {
        let mut undo = self
            .undo
            .before
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut report = Vec::with_capacity(undo.len());
        let mut done: Vec<Utf8PathBuf> = Vec::with_capacity(undo.len());
        for (path, before) in undo.iter() {
            match before {
                Some(bytes) => {
                    std::fs::write(path, bytes).map_err(|err| {
                        RuneError::new(
                            ErrorCode::Internal,
                            format!("`{path}` could not be restored: {err}"),
                        )
                    })?;
                    report.push(format!("restored {path}"));
                }
                None => {
                    // A file that did not exist before is removed, which is what
                    // undoing its creation means.
                    match std::fs::remove_file(path) {
                        Ok(()) => report.push(format!("removed {path}")),
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                            report.push(format!("{path} was already gone"));
                        }
                        Err(err) => {
                            return Err(RuneError::new(
                                ErrorCode::Internal,
                                format!("`{path}` could not be removed: {err}"),
                            ));
                        }
                    }
                }
            }
            done.push(path.clone());
        }
        for path in done {
            undo.remove(&path);
        }
        // Everything recorded was put back, so the saved pre-images are spent.
        if let Some(dir) = lock_value(&self.undo.preimage_dir).as_deref() {
            let _ = std::fs::remove_dir_all(dir);
            self.undo
                .preimage_count
                .store(0, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(report)
    }

    /// Waits, once per turn, for the start snapshot before a tool that can change files.
    pub(super) fn wait_for_checkpoint(&self, name: &str) {
        let Some(checkpoints) = &self.undo.checkpoints else {
            return;
        };
        if self
            .registry
            .get(name)
            .is_none_or(rune_tools::Tool::is_read_only)
        {
            return;
        }
        let turn = checkpoints.turn();
        let waited = self
            .undo
            .waited
            .swap(turn, std::sync::atomic::Ordering::SeqCst);
        if waited != turn && !checkpoints.wait_for_start(CHECKPOINT_WAIT) {
            self.checkpoint_notice(format!(
                "checkpoint for turn {turn} was not ready; restoring this turn may be incomplete"
            ));
        }
        self.show_checkpoint_notices();
    }

    /// Moves the checkpoint worker's pending lines into the transcript.
    pub(super) fn show_checkpoint_notices(&self) {
        let pending = std::mem::take(
            &mut *self
                .undo
                .notices
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for line in pending {
            self.checkpoint_notice(line);
        }
    }

    pub(super) fn checkpoint_notice(&self, line: String) {
        if rune_agent::acting::seq().is_some() {
            return self.draw_notice(&line);
        }
        let mut lines = self.narration_rows();
        lines.extend(self.entry_rows(&[Entry::notice(line)]));
        self.commit_lines(&lines);
    }
}

/// Puts back what the session changed and reports each file.
///
/// A file that could not be restored is reported and the rest are still
/// attempted, because leaving the user with half their files back and no
/// explanation is worse than a partial undo they can see.
pub(super) fn report_undo(
    host: &SessionHost,
    sink: &mut LockedSink,
    ask: RestoreAsk,
) -> Result<()> {
    if let Some(lines) = host.checkpoint_restore(ask, false) {
        flush_lines(host, sink, &lines)?;
        return Ok(());
    }
    if matches!(ask, RestoreAsk::Redo | RestoreAsk::RedoConfirm) {
        flush_lines(host, sink, &["nothing to redo".to_owned()])?;
        return Ok(());
    }
    if !host.can_undo() {
        flush_lines(
            host,
            sink,
            &["nothing to undo: this session has not changed any file".to_owned()],
        )?;
        return Ok(());
    }
    match host.undo() {
        Ok(lines) => flush_lines(host, sink, &lines)?,
        Err(err) => {
            let mut lines = vec![err.to_string()];
            if let Some(hint) = err.hint() {
                lines.push(format!("hint: {hint}"));
            }
            flush_lines(host, sink, &lines)?;
        }
    }
    Ok(())
}

/// The refusal for a restore whose turn has no checkpoint.
pub(super) fn no_checkpoint(turn: u64) -> RuneError {
    RuneError::new(
        ErrorCode::NotFound,
        format!("no checkpoint for turn {turn} in this session"),
    )
}

/// A unified diff in the direction undo applies, with three context lines.
///
/// One hunk covers the changed region. Common leading and trailing lines are
/// kept as context, so work is linear even for large, unrelated file contents.
fn undo_diff(path: &Utf8Path, current: Option<&[u8]>, original: Option<&[u8]>) -> Vec<String> {
    if current == original {
        return vec!["no byte changes".to_owned()];
    }
    let old_label = current.map_or_else(|| "/dev/null".to_owned(), |_| path.to_string());
    let new_label = original.map_or_else(|| "/dev/null".to_owned(), |_| path.to_string());
    let mut lines = vec![format!("--- {old_label}"), format!("+++ {new_label}")];
    let old_bytes = current.unwrap_or_default();
    let new_bytes = original.unwrap_or_default();
    let text = std::str::from_utf8(old_bytes)
        .ok()
        .zip(std::str::from_utf8(new_bytes).ok());
    let Some((old, new)) = text.filter(|_| !old_bytes.contains(&0) && !new_bytes.contains(&0))
    else {
        lines.push(format!(
            "binary contents differ ({} -> {} bytes)",
            old_bytes.len(),
            new_bytes.len()
        ));
        return lines;
    };
    let old: Vec<_> = old.split_inclusive('\n').collect();
    let new: Vec<_> = new.split_inclusive('\n').collect();
    let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let start = prefix.saturating_sub(3);
    let context_end = suffix.min(3);
    let old_end = old.len().saturating_sub(suffix);
    let new_end = new.len().saturating_sub(suffix);
    let old_hunk_end = old_end.saturating_add(context_end);
    let new_hunk_end = new_end.saturating_add(context_end);
    let old_count = old_hunk_end.saturating_sub(start);
    let new_count = new_hunk_end.saturating_sub(start);
    lines.push(format!(
        "@@ -{},{} +{},{} @@",
        if old_count == 0 {
            start
        } else {
            start.saturating_add(1)
        },
        old_count,
        if new_count == 0 {
            start
        } else {
            start.saturating_add(1)
        },
        new_count,
    ));
    for (marker, body) in [
        (' ', &old[start..prefix]),
        ('-', &old[prefix..old_end]),
        ('+', &new[prefix..new_end]),
        (' ', &old[old_end..old_hunk_end]),
    ] {
        for line in body {
            lines.push(format!(
                "{marker}{}",
                line.strip_suffix('\n').unwrap_or(line)
            ));
            if !line.ends_with('\n') {
                lines.push("\\ No newline at end of file".to_owned());
            }
        }
    }
    lines
}

/// The changes this session's file tools made, one viewer entry per file:
/// `--- a/{path}` and `+++ b/{path}` (or `/dev/null`), then the hunks with
/// line numbers. Limited to paths at or under `under` when given.
pub(super) fn diff_entries(
    host: &SessionHost,
    under: Option<&str>,
) -> std::result::Result<Vec<Entry>, String> {
    let workspace = host.context.workspace().to_owned();
    let limit = under.map(|path| {
        let path = Utf8Path::new(path.trim_end_matches('/'));
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            workspace.join(path)
        }
    });
    let originals = lock_value(&host.undo.before).clone();
    let mut entries = Vec::new();
    for (path, original) in &originals {
        if limit.as_ref().is_some_and(|limit| !path.starts_with(limit)) {
            continue;
        }
        let current = std::fs::read(path).ok();
        if current == *original {
            continue;
        }
        let shown = path.strip_prefix(&workspace).map_or_else(
            |_| path.to_string(),
            |relative| relative.as_str().replace('\\', "/"),
        );
        let old_label = original
            .as_ref()
            .map_or_else(|| "/dev/null".to_owned(), |_| format!("a/{shown}"));
        let new_label = current
            .as_ref()
            .map_or_else(|| "/dev/null".to_owned(), |_| format!("b/{shown}"));
        let old = original.as_deref().unwrap_or_default();
        let new = current.as_deref().unwrap_or_default();
        let text = std::str::from_utf8(old)
            .ok()
            .zip(std::str::from_utf8(new).ok())
            .filter(|_| !old.contains(&0) && !new.contains(&0));
        let body = match text {
            Some((old, new)) => rune_term::diff::render(
                &rune_term::diff::hunks(old, new, 1),
                &rune_term::diff::DiffStyle::plain(),
                None,
                usize::from(host.width()),
                host.ascii,
            )
            .join("\n"),
            None => format!("binary file {shown} changed"),
        };
        entries.push(Entry::notice(format!(
            "--- {old_label}\n+++ {new_label}\n{body}"
        )));
    }
    if entries.is_empty() {
        return Err(under.map_or_else(
            || "no changes in this session".to_owned(),
            |path| format!("no changes under {path}"),
        ));
    }
    Ok(entries)
}

/// Adds a finished turn to the usage ledger.
///
/// A ledger write must never end a session, so a failure is reported and the
/// session continues: losing an accounting record is better than losing the
/// conversation, which is already on disk.
/// Longest a changing tool call waits for its turn's start snapshot.
const CHECKPOINT_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Longest a command waits for snapshots before it, when undo has to be able to
/// take it back. After that the user is asked instead.
pub(super) const HOLD_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Starts the snapshot worker when checkpoints are on and the workspace is a git work tree.
///
/// A store that cannot be opened is reported once and the session runs without it.
pub(super) fn start_checkpoints(
    paths: &Paths,
    workspace: &Utf8Path,
    enabled: bool,
    session: &str,
    recorder: &Arc<Mutex<Recorder>>,
    notices: &Arc<Mutex<Vec<String>>>,
) -> (Option<crate::checkpoint::Checkpoints>, bool) {
    if !enabled {
        return (None, false);
    }
    let sink = Arc::clone(notices);
    let notify: crate::checkpoint::Notify = Arc::new(move |line| {
        sink.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(line);
    });
    let recorder = Arc::clone(recorder);
    let record: crate::checkpoint::Record = Arc::new(move |event| {
        recorder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .workspace_checkpoint(event)
    });
    crate::checkpoint::open(paths, workspace, session, record, notify)
}

/// The notice a session without a repository shows the first time a command runs.
const NO_REPOSITORY_NOTICE: &str =
    "changes made by commands cannot be undone here (no git repository)";

/// Edit pre-images read back from a session's folder.
#[derive(Debug, Default)]
pub(super) struct LoadedPreimages {
    /// The original bytes of each file, or `None` for a file that did not exist.
    pub(super) undo: BTreeMap<Utf8PathBuf, Option<Vec<u8>>>,
    /// Records found, so new ones are numbered after them.
    pub(super) count: usize,
    /// One line for each record whose bytes are missing.
    pub(super) notices: Vec<String>,
}

/// One line of `preimages/index.jsonl`.
#[derive(serde::Serialize, serde::Deserialize)]
struct PreimageRecord {
    path: Utf8PathBuf,
    file: Option<String>,
}

/// Saves the pre-image of `path` as record `number` in `dir`.
fn persist_preimage(
    dir: &Utf8Path,
    number: usize,
    path: &Utf8Path,
    bytes: Option<&[u8]>,
) -> Result<()> {
    let mut file = None;
    if let Some(bytes) = bytes {
        let name = format!("{number}.bin");
        rune_core::paths::write_private_bytes(&dir.join(&name), bytes)?;
        file = Some(name);
    }
    let line = serde_json::to_string(&PreimageRecord {
        path: path.to_owned(),
        file,
    })
    .map_err(|err| RuneError::new(ErrorCode::Internal, err.to_string()))?;
    let index = dir.join("index.jsonl");
    let mut text = std::fs::read_to_string(&index).unwrap_or_default();
    text.push_str(&line);
    text.push('\n');
    rune_core::paths::write_private(&index, &text)
}

/// Reads the pre-images a session saved; the first record per path wins.
pub(super) fn load_preimages(dir: &Utf8Path) -> LoadedPreimages {
    let mut loaded = LoadedPreimages::default();
    let Ok(text) = std::fs::read_to_string(dir.join("index.jsonl")) else {
        return loaded;
    };
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let Ok(record) = serde_json::from_str::<PreimageRecord>(line) else {
            continue;
        };
        loaded.count = loaded.count.saturating_add(1);
        if loaded.undo.contains_key(&record.path) {
            continue;
        }
        let mut bytes = None;
        if let Some(name) = &record.file {
            let Ok(read) = std::fs::read(dir.join(name)) else {
                loaded
                    .notices
                    .push(format!("undo record for {} is missing", record.path));
                continue;
            };
            bytes = Some(read);
        }
        loaded.undo.insert(record.path, bytes);
    }
    loaded
}

/// Returns the single file a content-rewriting tool call will change.
///
/// Renames are captured separately because they affect two paths. A tool that
/// changes something else, such as the shell, is not tracked: what
/// a shell command changed is not knowable from its arguments, and pretending
/// otherwise would offer an undo that does not undo.
pub(super) fn mutating_path<'a>(
    name: &str,
    arguments: &'a serde_json::Value,
) -> Option<&'a Utf8Path> {
    if name != "write_file" && name != "edit_file" {
        return None;
    }
    arguments
        .get("path")
        .and_then(serde_json::Value::as_str)
        .map(Utf8Path::new)
}

fn preview_snapshot(path: &Utf8Path) -> Result<Option<Vec<u8>>> {
    use std::io::Read as _;
    let cap = rune_tools::mutation::MAX_WRITE_BYTES;
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_file() {
        return Err(RuneError::new(
            ErrorCode::UnsafePath,
            "undo preview requires a regular file",
        ));
    }
    let file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(RuneError::new(
            ErrorCode::UnsafePath,
            "undo preview requires a regular file",
        ));
    }
    if metadata.len() > cap as u64 {
        return Err(RuneError::too_large(
            "undo preview",
            cap.saturating_add(1),
            cap,
        ));
    }
    let mut bytes = Vec::new();
    file.take((cap as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > cap {
        return Err(RuneError::too_large("undo preview", bytes.len(), cap));
    }
    Ok(Some(bytes))
}

/// Refuse a rename before mutation if its undo preimage cannot be captured.
pub(super) fn rename_snapshot(path: &Utf8Path) -> Result<Vec<u8>> {
    use std::io::Read as _;
    let cap = rune_tools::mutation::MAX_WRITE_BYTES;
    if !std::fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(RuneError::new(
            ErrorCode::UnsafePath,
            "rename source must be a regular file",
        ));
    }
    let file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(RuneError::new(
            ErrorCode::UnsafePath,
            "rename source must be a regular file",
        ));
    }
    if metadata.len() > cap as u64 {
        return Err(RuneError::too_large(
            "rename snapshot",
            metadata.len() as usize,
            cap,
        ));
    }
    let mut bytes = Vec::new();
    file.take((cap as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > cap {
        return Err(RuneError::too_large("rename snapshot", bytes.len(), cap));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests;

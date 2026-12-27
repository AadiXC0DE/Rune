//! Putting files back: `/undo` and `/redo`, from the snapshots of a git work tree
//! or from what each file held before its first change.

use std::sync::{Arc, Mutex};

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::SortedMap;
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::id::SessionId;
use rune_core::paths::{Paths, content_of, is_absent, plain_reason, put_in_place};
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
    pub(super) before: Mutex<SortedMap<Utf8PathBuf, Option<Vec<u8>>>>,
    /// What the user made of such a file later, where the session went on to change
    /// it again. `/undo` goes back to that first, and then to `before`.
    pub(super) theirs: Mutex<SortedMap<Utf8PathBuf, Option<Vec<u8>>>>,
    /// What each of those files held after the last change of a tool, by its hash.
    /// One that holds something else now is asked about before it goes back, and so is
    /// one of an earlier run of which that is not known.
    pub(super) left: Mutex<Vec<(Utf8PathBuf, Option<u64>)>>,
    /// The files that could not be read before a tool was to change them, with the
    /// reason. What such a file held is not known, so undo names it and leaves it alone.
    pub(super) unread: Mutex<Vec<(Utf8PathBuf, String)>>,
    /// Workspace snapshots at turn boundaries, when the workspace is a git work tree.
    pub(super) checkpoints: Option<crate::checkpoint::Checkpoints>,
    /// Who changed files during the turn that ran last.
    pub(super) own: Mutex<Option<crate::checkpoint::Own>>,
    /// Turn whose start snapshot a changing tool call already waited for.
    pub(super) waited: std::sync::atomic::AtomicU64,
    /// Lines the checkpoint worker asked to show, not yet in the transcript.
    notices: Arc<Mutex<Vec<String>>>,
    /// Where edit pre-images are kept on disk when checkpoints are on but the
    /// workspace has no git repository.
    pub(super) preimage_dir: Mutex<Option<Utf8PathBuf>>,
    /// Pre-images written to `preimage_dir` so far.
    pub(super) preimage_count: std::sync::atomic::AtomicUsize,
    /// The files the user closed in a review, each in the state they saw.
    pub(super) closed: Mutex<super::review::Closed>,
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
        loaded: LoadedPreimages,
    ) -> Self {
        Self {
            before: Mutex::new(loaded.undo),
            theirs: Mutex::new(loaded.theirs),
            left: Mutex::new(loaded.left),
            checkpoints,
            notices,
            preimage_dir: Mutex::new(preimage_dir),
            preimage_count: std::sync::atomic::AtomicUsize::new(loaded.count),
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
        let path = self.keyed(path);
        if lock_value(&self.undo.before).contains_key(&path) {
            return;
        }
        // Only a file that is not there is recorded as absent, since undoing a creation
        // removes it.
        match content_of(&self.at(&path)) {
            Ok(before) => self.remember_as(path, before),
            Err(error) if self.undo.checkpoints.is_none() => {
                let mut unread = lock_value(&self.undo.unread);
                unread.retain(|(known, _)| *known != path);
                unread.push((path, plain_reason(&error)));
            }
            Err(_) => {}
        }
    }

    /// Keeps `before` as what the file held before the session changed it, unless
    /// something is kept of it already. `path` is [`Self::keyed`].
    pub(super) fn remember_as(&self, path: Utf8PathBuf, before: Option<Vec<u8>>) {
        let mut undo = lock_value(&self.undo.before);
        if undo.contains_key(&path) {
            return;
        }
        self.save_preimage(&path, before.as_deref(), false);
        if self.undo.checkpoints.is_none() {
            self.leave(path.clone());
        }
        undo.insert(path, before);
    }

    /// Where the file of a record is.
    fn at(&self, key: &Utf8Path) -> Utf8PathBuf {
        self.context.workspace().join(key)
    }

    /// The one name a file has in these records, however a call spells it: from the
    /// workspace on, or as given for one elsewhere.
    pub(super) fn keyed(&self, path: &Utf8Path) -> Utf8PathBuf {
        use crate::checkpoint::spelled;
        let workspace = spelled(self.context.workspace());
        let named = rune_tools::resolve(&self.context, path.as_str())
            .map_or_else(|_| path.to_owned(), |resolved| resolved.path);
        spelled(&named).strip_prefix(&workspace).map_or_else(
            |_| path.to_owned(),
            |inside| inside.as_str().replace('\\', "/").into(),
        )
    }

    /// Keeps a file somebody else changed while the turn ran, before a tool
    /// replaces it.
    pub(super) fn keep_outside_change(&self, raw: &str, path: &Utf8Path, mixed: bool) {
        if let (Some(_), Some(paths)) = (&self.undo.checkpoints, &self.usage_paths) {
            let told = crate::checkpoint::keep_replaced(
                self.undo.checkpoints.as_ref(),
                &paths.sessions_dir(),
                &self.session_id_name(),
                self.context.workspace(),
                &crate::checkpoint::Replaced { raw, path, mixed },
            );
            if let Some(told) = told {
                self.checkpoint_notice(told);
            }
            return;
        }
        // The first time a file is changed it is remembered as it is anyway.
        let key = self.keyed(Utf8Path::new(raw));
        if lock_value(&self.undo.before).contains_key(&key)
            && let Ok(bytes) = std::fs::read(path)
        {
            self.save_preimage(&key, Some(&bytes), true);
            lock_value(&self.undo.theirs).insert(key, Some(bytes));
        }
    }

    /// Notes what a tool left its files as, once the hooks after it have run.
    pub(super) fn note_left(&self, result: &rune_agent::turn::CallResult) {
        let name = &result.call.name;
        if self.undo.checkpoints.is_some()
            || !result.executed
            || !rune_agent::verify::names_paths(name)
        {
            return;
        }
        let arguments = serde_json::from_str(&result.call.arguments).unwrap_or_default();
        let files = rune_agent::verify::paths_in(name, &arguments);
        if result.output.is_error {
            self.forget_unchanged(&files);
        } else {
            self.note_left_of(&files);
        }
    }

    /// Drops what was remembered of files for a call that failed, where they are as they
    /// were: the session did not change them.
    fn forget_unchanged(&self, files: &[String]) {
        for path in files {
            let path = self.keyed(Utf8Path::new(path));
            lock_value(&self.undo.unread).retain(|(known, _)| *known != path);
            let mut before = lock_value(&self.undo.before);
            let same = before
                .get(&path)
                .is_some_and(|was| content_of(&self.at(&path)).is_ok_and(|now| now == *was));
            if same && !lock_value(&self.undo.theirs).contains_key(&path) {
                before.remove(&path);
                lock_value(&self.undo.left).retain(|(known, _)| *known != path);
                self.save_record(&PreimageRecord {
                    spent: true,
                    ..PreimageRecord::of(&path)
                });
            }
        }
    }

    /// Notes what these files hold now, as what the session left them with.
    pub(super) fn note_left_of(&self, files: &[String]) {
        for path in files {
            let path = self.keyed(Utf8Path::new(path));
            if lock_value(&self.undo.before).contains_key(&path) {
                let left = self.leave(path.clone());
                self.save_record(&PreimageRecord {
                    left: Some(left.map_or_else(String::new, |left| left.to_string())),
                    ..PreimageRecord::of(&path)
                });
            }
        }
    }

    /// Notes what a file holds now, as what a tool left it with, and returns it.
    fn leave(&self, path: Utf8PathBuf) -> Option<u64> {
        let now = hash(content_of(&self.at(&path)).ok().flatten().as_deref());
        let mut left = lock_value(&self.undo.left);
        left.retain(|(known, _)| *known != path);
        left.push((path, now));
        now
    }

    /// The files undo would replace although they changed after a tool had changed
    /// them, or may have.
    fn changed_since(&self) -> Vec<String> {
        let before = lock_value(&self.undo.before);
        let left = lock_value(&self.undo.left);
        before
            .iter()
            .filter(|(path, before)| {
                // Of one that cannot be read now nobody knows what it holds.
                let Ok(now) = content_of(&self.at(path)) else {
                    return true;
                };
                let left = left.iter().find(|(known, _)| known == *path);
                now != **before && left.is_none_or(|(_, left)| *left != hash(now.as_deref()))
            })
            .map(|(path, _)| format!("M {path}"))
            .collect()
    }

    /// Writes an undo record to disk in a session without a repository.
    fn save_preimage(&self, path: &Utf8Path, bytes: Option<&[u8]>, theirs: bool) {
        if let Some(dir) = lock_value(&self.undo.preimage_dir).as_deref() {
            let number = self
                .undo
                .preimage_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1);
            if let Err(err) = persist_preimage(dir, number, path, bytes, theirs) {
                self.checkpoint_notice(format!(
                    "the undo record for {path} was not saved: {}",
                    err.message()
                ));
            }
        }
    }

    /// Adds a line to the undo records on disk, in a session that keeps them there.
    fn save_record(&self, record: &PreimageRecord) {
        if let Some(dir) = lock_value(&self.undo.preimage_dir).as_deref()
            && let Err(err) = append_record(dir, record)
        {
            self.checkpoint_notice(format!(
                "the undo record for {} was not saved: {}",
                record.path,
                err.message()
            ));
        }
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
        // What is known of the last one bears on this one.
        self.show_checkpoint_notices();
        let (lines, update) = crate::checkpoint::undo_or_redo(checkpoints, ask, dry_run);
        if let Some(update) = update {
            queue(&self.prefix.updates, PendingUpdate::files(update));
        }
        if !dry_run {
            self.index_files();
        }
        Some(lines)
    }

    /// Waits for the snapshots that a step to another session, or `back` in this one, needs,
    /// beside a prompt that stays alive. Returns false when the user did not wait.
    pub(super) fn wait_for_snapshots(
        &self,
        back: bool,
        reader: &mut rune_term::input::KeyReader,
        out: &super::LiveSink,
    ) -> Result<bool> {
        let checkpoints = self.undo.checkpoints.as_ref();
        let Some(thread) = checkpoints.and_then(|checkpoints| checkpoints.still_writing(back))
        else {
            return Ok(true);
        };
        let doing = "saving the project for undo, which takes a moment the first time".to_owned();
        if reader.is_active() && !self.accessible {
            return super::setup::wait_beside(self, reader, out, &|| vec![doing.clone()], &thread);
        }
        self.checkpoint_notice(doing);
        let _ = thread.join();
        Ok(true)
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
            &mut |timeline| {
                let start = timeline
                    .before_turn(turn)
                    .ok_or_else(|| no_checkpoint(turn))?;
                Ok(Some(RestoreRequest {
                    turn,
                    target: start.tree,
                    direction: rune_session::event::RestoreDirection::Turn,
                    by_id: false,
                    rest: false,
                }))
            },
            force,
            dry_run,
        )?;
        let Some((_, report)) = outcome else {
            return Err(no_checkpoint(turn));
        };
        if !dry_run && let RestoreReport::Done(restored) = &report {
            let line = restored.told(&format!("before turn {turn}"));
            queue(&self.prefix.updates, PendingUpdate::files(line));
            self.index_files();
        }
        Ok(report)
    }

    /// Returns whether anything is available to undo.
    fn can_undo(&self) -> bool {
        !lock_value(&self.undo.before).is_empty() || !lock_value(&self.undo.unread).is_empty()
    }

    /// One line for each file of which nothing is known from before.
    fn unread_lines(&self, done: bool) -> Vec<String> {
        let line = |(path, why): &(Utf8PathBuf, String)| {
            let missed = crate::beside::Missed {
                path: path.to_string(),
                why: format!("it could not be read before a tool changed it: {why}"),
            };
            missed.line(done)
        };
        lock_value(&self.undo.unread).iter().map(line).collect()
    }

    /// Describes the current-to-original changes without consuming undo records.
    pub(super) fn preview_undo(&self) -> Vec<String> {
        let undo = self
            .undo
            .before
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let unread = self.unread_lines(false);
        if undo.is_empty() && unread.is_empty() {
            return vec!["nothing to undo: this session has not changed any file".to_owned()];
        }
        let mut lines = vec!["undo preview (files and mutation journal unchanged)".to_owned()];
        let theirs = lock_value(&self.undo.theirs);
        for (path, original) in undo.iter() {
            let original = theirs.get(path).unwrap_or(original);
            let current = match preview_snapshot(&self.at(path)) {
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
        lines.extend(unread);
        lines
    }

    /// Puts every changed file back and forgets the record.
    ///
    /// Returns one line per file, describing what was done or why it could not
    /// be. A file that could not be restored stays undoable.
    fn undo(&self) -> Result<Vec<String>> {
        let mut undo = self
            .undo
            .before
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut report = Vec::with_capacity(undo.len());
        let mut done: Vec<Utf8PathBuf> = Vec::with_capacity(undo.len());
        let mut theirs = lock_value(&self.undo.theirs);
        for (path, before) in undo.iter() {
            let failed = |verb: &str, error: &std::io::Error| {
                format!(
                    "`{path}` could not be {verb}, so it stays as it is: {}",
                    plain_reason(error)
                )
            };
            // Nobody can say what would be lost with it.
            if let Err(error) = content_of(&self.at(path)) {
                report.push(failed("read", &error));
                continue;
            }
            if self.at(path).is_symlink() {
                report.push(format!("`{path}` is a link by now, so it stays as it is"));
                continue;
            }
            if let Some(Some(bytes)) = theirs.get(path) {
                if let Err(error) = put_in_place(&self.at(path), bytes, None, true) {
                    report.push(failed("restored", &error));
                    continue;
                }
                theirs.remove(path);
                let left = self.leave(path.clone());
                self.save_record(&PreimageRecord {
                    theirs: true,
                    spent: true,
                    ..PreimageRecord::of(path)
                });
                self.save_record(&PreimageRecord {
                    left: Some(left.map_or_else(String::new, |left| left.to_string())),
                    ..PreimageRecord::of(path)
                });
                report.push(format!(
                    "restored {path} as it was saved outside this session; /undo again goes \
                     back to before this session changed it"
                ));
                continue;
            }
            let line = match before {
                Some(bytes) => put_in_place(&self.at(path), bytes, None, true)
                    .map(|()| format!("restored {path}")),
                // A file that did not exist before is removed, which is what
                // undoing its creation means.
                None => match std::fs::remove_file(self.at(path)) {
                    Ok(()) => Ok(format!("removed {path}")),
                    Err(err) if is_absent(&err) => Ok(format!("{path} was already gone")),
                    Err(err) => Err(err),
                },
            };
            match line {
                Ok(line) => {
                    report.push(line);
                    done.push(path.clone());
                }
                Err(err) => {
                    let verb = if before.is_some() {
                        "restored"
                    } else {
                        "removed"
                    };
                    report.push(failed(verb, &err));
                }
            }
        }
        for path in done {
            undo.remove(&path);
            if !undo.is_empty() {
                self.save_record(&PreimageRecord {
                    spent: true,
                    ..PreimageRecord::of(&path)
                });
            }
        }
        report.extend(self.unread_lines(true));
        self.index_files();
        // Everything recorded was put back, so the saved pre-images are spent.
        if undo.is_empty()
            && let Some(dir) = lock_value(&self.undo.preimage_dir).as_deref()
        {
            let _ = std::fs::remove_dir_all(dir);
            self.undo
                .preimage_count
                .store(0, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(report)
    }

    /// Waits, once per turn, for the start snapshot before a tool that can change files,
    /// and keeps what those hold while there is none.
    pub(super) fn wait_for_checkpoint(&self, name: &str, arguments: &serde_json::Value) {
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
        let context = self.turn_context();
        let change = crate::checkpoint::changes_of(&context, &self.hooks, name, arguments);
        self.before_changing(checkpoints, change);
    }

    /// The same before a `change` that is known.
    pub(super) fn before_changing(
        &self,
        checkpoints: &crate::checkpoint::Checkpoints,
        change: crate::checkpoint::Change,
    ) {
        let turn = checkpoints.turn();
        let waited = self
            .undo
            .waited
            .swap(turn, std::sync::atomic::Ordering::SeqCst);
        let workspace = self.context.workspace();
        checkpoints.before_change(waited != turn, workspace, change, &|line| {
            self.checkpoint_notice(line);
        });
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

/// Names a turn by the message that began it, which is what one remembers: `before
/// "fix the sum"` for `before turn 1`.
fn by_its_message(host: &SessionHost, line: &str) -> String {
    /// The most columns of the message.
    const SHOWN: usize = 40;
    let named = || {
        let (before, number) = line.rsplit_once(" turn ")?;
        let number: u64 = number.parse().ok()?;
        let recorder = host.recorder.as_ref()?;
        let messages = crate::session_log::user_messages(&lock_value(recorder)).ok()?;
        let message = messages
            .iter()
            .find(|message| message.turn == Some(number))?;
        let words = message
            .text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let words = super::text::shorten(&words, SHOWN, host.ascii);
        Some(format!("{before} \"{words}\""))
    };
    named().unwrap_or_else(|| line.to_owned())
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
    if let Some(mut lines) = host.checkpoint_restore(ask, false) {
        let restored = lines
            .first()
            .is_some_and(|line| line.starts_with("restored "));
        if let Some(first) = lines.first_mut().filter(|_| restored) {
            *first = by_its_message(host, first);
        }
        // Where nothing went back there is nothing to bring.
        let any = !lines
            .first()
            .is_some_and(|line| line.starts_with("restored 0 of "));
        if restored && any && matches!(ask, RestoreAsk::Undo | RestoreAsk::UndoConfirm) {
            lines.push("/redo brings it back".to_owned());
        }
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
    let changed = host.changed_since();
    if ask == RestoreAsk::Undo && !changed.is_empty() {
        let mut lines = vec![crate::checkpoint::OUTSIDE_CHANGES.to_owned()];
        lines.extend(changed);
        lines.push("run /undo confirm to go back anyway, which replaces them for good".to_owned());
        return flush_lines(host, sink, &lines);
    }
    match host.undo() {
        Ok(lines) => {
            queue(
                &host.prefix.updates,
                PendingUpdate::files(told_undone(&lines)),
            );
            flush_lines(host, sink, &lines)?;
        }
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

/// What the model is told of an undo without checkpoints: it would otherwise go on from
/// files that are not there.
fn told_undone(lines: &[String]) -> String {
    /// Most files named.
    const NAMED: usize = 20;
    let more = lines.len().saturating_sub(NAMED);
    let more = if more == 0 {
        String::new()
    } else {
        format!("; and {more} more")
    };
    let named = lines.get(..NAMED).unwrap_or(lines).join("; ");
    format!(
        "The user took back what this session had changed in files: {named}{more}. Read them          before you rely on what they hold."
    )
}

/// A hash of what was read of a file, `None` for one that is not there. It is kept on
/// disk, so another build of Rune has to come to the same.
fn hash(content: Option<&[u8]>) -> Option<u64> {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(content?);
    let first = digest.first_chunk::<8>()?;
    Some(u64::from_le_bytes(*first))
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

/// Adds a finished turn to the usage ledger.
///
/// A ledger write must never end a session, so a failure is reported and the
/// session continues: losing an accounting record is better than losing the
/// conversation, which is already on disk.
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
    pub(super) undo: SortedMap<Utf8PathBuf, Option<Vec<u8>>>,
    /// What somebody else made of one later, the last of them.
    pub(super) theirs: SortedMap<Utf8PathBuf, Option<Vec<u8>>>,
    /// What the session left each with, by its hash, as far as it is known.
    pub(super) left: Vec<(Utf8PathBuf, Option<u64>)>,
    /// Records found, so new ones are numbered after them.
    pub(super) count: usize,
    /// One line for each record whose bytes are missing.
    pub(super) notices: Vec<String>,
}

impl LoadedPreimages {
    /// Leaves out the files of folders the session worked in before the one it is in
    /// now: they are not what it changes here.
    pub(super) fn keep_those_of(&mut self, paths: &Paths, id: &SessionId) {
        if self.undo.is_empty() && self.theirs.is_empty() {
            return;
        }
        let Ok(log) = rune_session::store::load_read_only(&paths.session_dir(id)) else {
            return;
        };
        let mut before: Vec<String> = log
            .events
            .into_iter()
            .filter_map(|frame| match frame.event {
                rune_session::event::SessionEvent::WorkspaceSet { workspace } => {
                    Some(rune_core::paths::display_path(&workspace))
                }
                _ => None,
            })
            .collect();
        let Some(here) = before.pop() else {
            return;
        };
        let elsewhere = |path: &Utf8Path| {
            let path = Utf8PathBuf::from(rune_core::paths::display_path(path.as_str()));
            !path.starts_with(&here) && before.iter().any(|folder| path.starts_with(folder))
        };
        self.undo.retain(|path, _| !elsewhere(path));
        self.theirs.retain(|path, _| !elsewhere(path));
        self.left.retain(|(path, _)| !elsewhere(path));
    }
}

/// One line of `preimages/index.jsonl`.
#[derive(serde::Serialize, serde::Deserialize)]
struct PreimageRecord {
    path: Utf8PathBuf,
    file: Option<String>,
    /// Whether it is what somebody else made of a file the session had changed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    theirs: bool,
    /// The hash of what a tool left the file with, empty for one that was gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    left: Option<String>,
    /// Whether what was kept of the file before has been put back.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    spent: bool,
}

impl PreimageRecord {
    /// A record of a file with nothing to say yet.
    fn of(path: &Utf8Path) -> Self {
        Self {
            path: path.to_owned(),
            file: None,
            theirs: false,
            left: None,
            spent: false,
        }
    }
}

/// Saves the pre-image of `path` as record `number` in `dir`.
fn persist_preimage(
    dir: &Utf8Path,
    number: usize,
    path: &Utf8Path,
    bytes: Option<&[u8]>,
    theirs: bool,
) -> Result<()> {
    let mut file = None;
    if let Some(bytes) = bytes {
        let name = format!("{number}.bin");
        rune_core::paths::write_private_bytes(&dir.join(&name), bytes)?;
        file = Some(name);
    }
    append_record(
        dir,
        &PreimageRecord {
            file,
            theirs,
            ..PreimageRecord::of(path)
        },
    )
}

fn append_record(dir: &Utf8Path, record: &PreimageRecord) -> Result<()> {
    let line = serde_json::to_string(record)
        .map_err(|err| RuneError::new(ErrorCode::Internal, err.to_string()))?;
    let index = dir.join("index.jsonl");
    let mut text = std::fs::read_to_string(&index).unwrap_or_default();
    text.push_str(&line);
    text.push('\n');
    rune_core::paths::write_private_atomic(&index, &text)
}

/// Reads the pre-images a session saved; the first record per path wins, and the last
/// of what somebody else made of it.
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
        if record.spent {
            loaded.theirs.remove(&record.path);
            if !record.theirs {
                loaded.undo.remove(&record.path);
            }
            continue;
        }
        if let Some(left) = record.left {
            loaded.left.retain(|(known, _)| *known != record.path);
            loaded.left.push((record.path, left.parse().ok()));
            continue;
        }
        if !record.theirs && loaded.undo.contains_key(&record.path) {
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
        if record.theirs {
            loaded.theirs.insert(record.path, bytes);
            continue;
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

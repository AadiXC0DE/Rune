//! Session directory layout, durable append, and the single-writer lock.
//!
//! A session directory holds one authority and one projection:
//!
//! - `events.jsonl` is the authority. Every other file can be deleted and
//!   rebuilt from it.
//! - `session.json` is the derived projection: what a list shows of the
//!   session, so that listing does without the log. It says how much of the log
//!   it describes. A reader adds what was written since, and reads the whole log
//!   when the two do not fit together. Atomic replacement gives readers a
//!   complete old or new projection, even if the writer is killed.
//! - `session.lock` is the advisory writer lock.
//!
//! One writer and any number of readers. A reader takes no lock and always sees
//! the last durable boundary: appends are a single `write` of a whole line
//! followed by an fsync, so a reader either sees the line or does not.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read as _, Write};
use std::str::FromStr;
use std::time::{Duration, Instant, SystemTime};

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::id::{EventSeq, SessionId};
use rune_core::paths::{self, Paths};
use serde::{Deserialize, Serialize};

use crate::event::{self, EventFrame, MAX_LOG_BYTES, SessionEvent};
use crate::live::{Activity, Ending, Record, Turn};

/// Name of the authoritative event log.
pub const EVENTS_FILE: &str = "events.jsonl";
/// Name of the derived metadata projection.
pub const METADATA_FILE: &str = "session.json";
/// Name of the advisory writer lock.
pub const LOCK_FILE: &str = "session.lock";

/// File holding the record of the writer that currently holds the lock.
///
/// Beside the lock file rather than inside it. A lock is held on the file it
/// names, and on a platform where that lock is mandatory the holder's own record
/// would be unreadable exactly when a refused writer needs to name the holder.
/// It also says what the holder does; see [`crate::live`].
pub const HOLDER_FILE: &str = "session.holder";

/// Schema version of the metadata projection.
pub const METADATA_VERSION: u32 = 1;

/// Most characters of the first message kept in the projection, which is
/// written again after every event. The list of `/resume` finds a session by them.
const FIRST_PROMPT_CHARS: usize = 2_000;

/// Milliseconds a removal waits for the lock, which a list can hold for a moment.
const REMOVE_WAIT_MS: u64 = 200;

/// Bytes a log may be ahead of `session.json` before a reader writes that anew. A
/// run that was killed leaves it far behind.
const LONG_TAIL: u64 = 64 * 1024;

/// Deadline for acquiring the writer lock, in milliseconds.
///
/// No tunable limit covers lock acquisition, and the choice is deliberate: a
/// writer holds the lock for the duration of one turn, so a ceiling measured in
/// seconds is long enough to ride out a slow append and short enough that a
/// user sees a clear failure rather than a hang.
pub const LOCK_DEADLINE_MS: u64 = 2_000;

/// Interval between lock attempts, in milliseconds.
const LOCK_POLL_MS: u64 = 5;

/// Token balance accumulated over a session.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct UsageTotal {
    /// Input tokens.
    pub input_tokens: u64,
    /// Output tokens.
    pub output_tokens: u64,
}

impl UsageTotal {
    /// Adds one report, saturating rather than wrapping.
    pub fn record(&mut self, input_tokens: u64, output_tokens: u64) {
        self.input_tokens = self.input_tokens.saturating_add(input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(output_tokens);
    }

    /// Returns the combined count.
    #[must_use]
    pub const fn total(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

/// The derived projection written to `session.json`.
///
/// Every field is derived from the event log, which is what makes the file
/// disposable. What follows `title` is absent in a file of an earlier version,
/// whose `log_bytes` then says that it describes nothing.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Metadata {
    /// Schema version of this projection.
    pub schema: u32,
    /// Session the projection describes.
    pub id: SessionId,
    /// Events recorded.
    pub events: u64,
    /// Last sequence number, or zero when the log is empty.
    pub last_seq: u64,
    /// Turns started.
    pub turns: u64,
    /// Accumulated usage.
    pub usage: UsageTotal,
    /// Session title, absent until one is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Bytes of the log, up to the end of a frame, that all of this describes.
    #[serde(default)]
    pub log_bytes: u64,
    /// When the last event was written, in milliseconds since the epoch.
    #[serde(default)]
    pub last_ms: u64,
    /// Workspace the session ran in, absent when none was recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Parent session, when this session is a child of another.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// Model selected last.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// How the first user message begins, absent until there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_prompt: Option<String>,
    /// How the last turn ended.
    #[serde(default)]
    pub ending: Ending,
}

impl Metadata {
    /// The metadata of an empty log.
    fn new(id: SessionId) -> Self {
        Self {
            schema: METADATA_VERSION,
            id,
            events: 0,
            last_seq: 0,
            turns: 0,
            usage: UsageTotal::default(),
            title: None,
            log_bytes: 0,
            last_ms: 0,
            workspace: None,
            parent: None,
            model: None,
            first_prompt: None,
            ending: Ending::default(),
        }
    }

    /// Takes the next frame of the log into account, all but its size.
    fn add(&mut self, frame: &EventFrame) {
        self.events = self.events.saturating_add(1);
        self.last_seq = frame.seq.0;
        self.last_ms = frame.timestamp_ms;
        self.ending.follow(&frame.event);
        match &frame.event {
            SessionEvent::TurnStarted { .. } => self.turns = self.turns.saturating_add(1),
            SessionEvent::UsageRecorded {
                input_tokens,
                output_tokens,
            } => self.usage.record(*input_tokens, *output_tokens),
            SessionEvent::TitleSet { title } => {
                self.title = Some(rune_core::secrets::mask_typed(title).into_owned());
            }
            SessionEvent::WorkspaceSet { workspace } => self.workspace = Some(workspace.clone()),
            SessionEvent::ChildOf { parent } => self.parent = Some(parent.clone()),
            SessionEvent::ModelSet(choice) => self.model = Some(choice.model.clone()),
            SessionEvent::UserMessage { text } if self.first_prompt.is_none() => {
                // Masked whole, as half a secret is not known for one. A log of an
                // earlier version can hold what is masked today.
                let text = rune_core::secrets::mask_typed(text);
                self.first_prompt = Some(text.chars().take(FIRST_PROMPT_CHARS).collect());
            }
            _ => {}
        }
    }

    /// Replaces `session.json` in one step, waiting for the disk when `durable`.
    fn save(&self, dir: &Utf8Path, durable: bool) -> Result<()> {
        let mut text = serde_json::to_string_pretty(self)?;
        text.push('\n');
        let path = dir.join(METADATA_FILE);
        if durable {
            paths::write_private_atomic(&path, &text)
        } else {
            paths::replace_private(&path, &text)
        }
    }
}

/// A session as a reader sees it: the events plus what they add up to.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SessionState {
    /// Session the state came from.
    pub id: SessionId,
    /// Events read, contiguous from sequence one.
    pub events: Vec<EventFrame>,
    /// Turns started.
    pub turns: u64,
    /// Accumulated usage.
    pub usage: UsageTotal,
    /// Session title, when one was set.
    pub title: Option<String>,
    /// Workspace the session ran in, absent when none was recorded.
    pub workspace: Option<String>,
    /// Parent session, when this session is a child of another.
    pub parent: Option<String>,
    /// Byte offset where a torn final frame was dropped, when one was.
    pub truncated_at: Option<u64>,
}

impl SessionState {
    /// Whether the user has said anything in it. One that was only opened holds
    /// nothing to come back to.
    #[must_use]
    pub fn has_message(&self) -> bool {
        self.events
            .iter()
            .any(|frame| matches!(frame.event, SessionEvent::UserMessage { .. }))
    }

    /// Returns its name, and those of the sessions it was branched from: what the
    /// conversation cost there counts against its spending limit.
    #[must_use]
    pub fn with_origins(&self) -> Vec<String> {
        let mut sessions = vec![self.id.to_string()];
        for frame in &self.events {
            if let SessionEvent::ForkedFrom { session, .. } = &frame.event
                && !sessions.contains(session)
            {
                sessions.push(session.clone());
            }
        }
        sessions
    }

    /// Finds saved conversation records by a case-insensitive literal fragment.
    ///
    /// Searches the authoritative frames, including records removed from model
    /// context by compaction and saved streaming fragments. Matches retain their
    /// original sequence, timestamp, schema and event content in log order.
    /// Metadata and record identifiers are not searched.
    pub fn search_records(&self, query: &str) -> Result<Vec<&EventFrame>> {
        if query.trim().is_empty() {
            return Err(RuneError::invalid_field("search", "search text is empty")
                .with_hint("pass a message, tool argument, or tool result fragment"));
        }
        let query = query.to_lowercase();
        let contains = |text: &str| text.to_lowercase().contains(&query);
        Ok(self
            .events
            .iter()
            .filter(|frame| match &frame.event {
                SessionEvent::UserMessage { text }
                | SessionEvent::AssistantMessage { text, .. }
                | SessionEvent::AssistantDelta { text, .. } => contains(text),
                SessionEvent::ToolCall {
                    name, arguments, ..
                } => contains(name) || contains(arguments),
                SessionEvent::ToolResult { output, .. } => contains(output),
                SessionEvent::Compaction { summary, .. } => contains(summary),
                _ => false,
            })
            .collect())
    }

    /// Writes the saved frames as stable schema-versioned JSONL in log order.
    ///
    /// Only typed event fields are serialized, excluding metadata, credentials,
    /// and unknown transport fields. Recorded message and tool content is kept
    /// as it is, except for secrets in a log from before they were masked. No
    /// export-time values or synthesized replay events are added.
    /// A torn tail, if present, is excluded as it is when reading the session.
    pub fn export_jsonl(&self, writer: impl Write) -> Result<()> {
        // Standard output would make a system call of every line.
        let mut writer = std::io::BufWriter::with_capacity(64 * 1024, writer);
        for frame in &self.events {
            let line = frame.encode()?;
            writeln!(writer, "{}", rune_core::secrets::mask_typed(&line))?;
        }
        writer.flush()?;
        Ok(())
    }

    /// Returns the last sequence number read.
    #[must_use]
    pub fn last_seq(&self) -> Option<EventSeq> {
        self.events.last().map(|frame| frame.seq)
    }

    /// Returns the number of events read.
    #[must_use]
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// Returns true when no event was read.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

/// Identity of the process holding the writer lock.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct LockHolder {
    /// Process id of the holder.
    pub pid: u32,
    /// Host the holder runs on, when the platform reports one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Milliseconds since the Unix epoch when the lock was taken.
    pub since_ms: u64,
}

/// An open session directory with the writer lock held.
///
/// Dropping the store clears the holder record before releasing the lock.
#[derive(Debug)]
pub struct SessionStore {
    id: SessionId,
    dir: Utf8PathBuf,
    log: File,
    /// The writer lock, held until drop clears the holder record and unlocks it.
    lock: File,
    /// The holder a clean exit would have cleared, when one was left behind.
    took_over: Option<LockHolder>,
    activity: Activity,
    /// What the whole log adds up to, those events included that `session.json`
    /// does not tell of yet.
    projection: std::cell::RefCell<Metadata>,
}

/// A successfully synced event, with a separate disposable projection outcome.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AppendReport {
    /// Sequence number of the durable event. Do not retry this event.
    pub seq: EventSeq,
    /// Repair warning when refreshing `session.json` failed.
    ///
    /// The event and in-memory totals are already committed. Rebuilding metadata
    /// or reopening the session after fixing the filesystem repairs the summary.
    pub metadata_warning: Option<RuneError>,
}

impl SessionStore {
    /// Creates a session directory and takes the writer lock.
    ///
    /// Fails when the session already has an event log, because resuming is
    /// [`SessionStore::open`] rather than creation.
    pub fn create(paths: &Paths, id: &SessionId) -> Result<Self> {
        paths.ensure_roots()?;
        paths::create_dir_private(&paths.sessions_dir())?;

        let dir = paths.session_dir(id);
        Self::create_in(&dir, id).map_err(|error| not_written(&dir, error))
    }

    fn create_in(dir: &Utf8Path, id: &SessionId) -> Result<Self> {
        let events = dir.join(EVENTS_FILE);
        if events.exists() {
            return Err(RuneError::new(
                ErrorCode::AlreadyExists,
                format!("session `{id}` already has an event log"),
            )
            .with_hint("open the session to resume it"));
        }

        paths::create_dir_private(dir)?;
        Self::open_with_deadline(dir, LOCK_DEADLINE_MS)
    }

    /// Opens an existing session directory and takes the writer lock.
    pub fn open(dir: &Utf8Path) -> Result<Self> {
        Self::open_with_deadline(dir, LOCK_DEADLINE_MS)
    }

    /// Opens a session directory, waiting at most `deadline_ms` for the lock.
    ///
    /// A torn final frame is dropped here, while the writer lock is held, so the
    /// next append starts at the last durable boundary. Appending onto a
    /// fragment instead would merge it with the new frame and turn one damaged
    /// line into a log that can no longer be read at all.
    pub fn open_with_deadline(dir: &Utf8Path, deadline_ms: u64) -> Result<Self> {
        Ok(Self::open_reading(dir, deadline_ms)?.0)
    }

    /// Opens an existing session as [`Self::open`] does and returns what its log
    /// holds, which has to be read for that, so nobody has to read it again.
    pub fn open_and_read(dir: &Utf8Path) -> Result<(Self, SessionState)> {
        Self::open_reading(dir, LOCK_DEADLINE_MS)
    }

    fn open_reading(dir: &Utf8Path, deadline_ms: u64) -> Result<(Self, SessionState)> {
        let id = id_from_dir(dir)?;
        let (lock, took_over, activity) = acquire_lock(dir, &id, deadline_ms)?;

        let log_path = dir.join(EVENTS_FILE);
        if !log_path.exists() {
            paths::write_private(&log_path, "")?;
        }
        let (mut state, projection) = read_whole(dir)?;
        if let Some(offset) = state.truncated_at.take() {
            let file = OpenOptions::new().write(true).open(&log_path)?;
            file.set_len(offset)?;
            file.sync_all()?;
        }

        let log = OpenOptions::new().append(true).open(&log_path)?;
        let store = Self {
            id,
            dir: dir.to_path_buf(),
            log,
            lock,
            took_over,
            activity,
            projection: std::cell::RefCell::new(projection),
        };
        store.rebuild_metadata()?;
        Ok((store, state))
    }

    /// Returns the session identifier.
    #[must_use]
    pub fn id(&self) -> SessionId {
        self.id
    }

    /// Returns the writer that left this session open without exiting
    /// cleanly, when the lock was taken over from one. The system releases a
    /// lock when its holder dies, so a record left behind names a dead holder.
    #[must_use]
    pub const fn took_over(&self) -> Option<&LockHolder> {
        self.took_over.as_ref()
    }

    /// Returns the handle that says what this process does with the session.
    ///
    /// The turns written to the log are followed without it.
    #[must_use]
    pub fn activity(&self) -> Activity {
        self.activity.clone()
    }

    /// Returns the session directory.
    #[must_use]
    pub fn dir(&self) -> &Utf8Path {
        &self.dir
    }

    /// Returns the path of the authoritative event log.
    #[must_use]
    pub fn events_path(&self) -> Utf8PathBuf {
        self.dir.join(EVENTS_FILE)
    }

    /// Returns the path of the derived metadata projection.
    #[must_use]
    pub fn metadata_path(&self) -> Utf8PathBuf {
        self.dir.join(METADATA_FILE)
    }

    /// Returns the sequence number the next append will use.
    #[must_use]
    pub fn next_seq(&self) -> EventSeq {
        EventSeq(self.projection.borrow().last_seq).next()
    }

    /// Returns the accumulated usage.
    #[must_use]
    pub fn usage(&self) -> UsageTotal {
        self.projection.borrow().usage
    }

    /// Returns the session title.
    #[must_use]
    pub fn title(&self) -> Option<String> {
        self.projection.borrow().title.clone()
    }

    /// Returns the number of turns started.
    #[must_use]
    pub fn turns(&self) -> u64 {
        self.projection.borrow().turns
    }

    /// Returns the derived metadata for this session.
    #[must_use]
    pub fn metadata(&self) -> Metadata {
        self.projection.borrow().clone()
    }

    /// Appends one event and fsyncs it, returning its durable sequence number
    /// and any metadata repair warning separately.
    ///
    /// The line is written whole, so a reader sees either all of it or none of
    /// it, and a torn tail can only ever be the last frame of the file.
    ///
    /// Once the event sync succeeds, projection failure cannot fail the append.
    /// Callers should report `metadata_warning` without retrying the event.
    pub fn append(&self, event: SessionEvent) -> Result<AppendReport> {
        self.append_all(std::iter::once(event))
    }

    /// Appends several events with one write, one sync and one metadata
    /// refresh, returning the report of the last.
    ///
    /// The whole batch is checked against the log's capacity before anything
    /// is written, so a batch that would not fit leaves the log unchanged. A
    /// batch of one is exactly `append`.
    pub fn append_all(
        &self,
        events: impl IntoIterator<Item = SessionEvent>,
    ) -> Result<AppendReport> {
        self.append_batch(events, true)
    }

    /// Appends events without syncing them or refreshing the metadata.
    ///
    /// The bytes reach the log file, so they outlive the process if it is
    /// killed, but not necessarily a power loss until [`SessionStore::sync`]
    /// runs. For a writer that records every step of a long run as it
    /// happens, where a sync per step would cost more than the step.
    pub fn append_unsynced(
        &self,
        events: impl IntoIterator<Item = SessionEvent>,
    ) -> Result<AppendReport> {
        self.append_batch(events, false)
    }

    /// Makes every appended event durable and refreshes the metadata.
    pub fn sync(&self) -> Result<AppendReport> {
        self.log.sync_data()?;
        let projection = self.projection.borrow();
        let seq = EventSeq(projection.last_seq);
        Ok(AppendReport {
            seq,
            metadata_warning: self.metadata_warning(&projection, seq),
        })
    }

    /// The warning for a metadata refresh that failed after `seq` was written.
    fn metadata_warning(&self, projection: &Metadata, seq: EventSeq) -> Option<RuneError> {
        projection.save(&self.dir, true).err().map(|error| {
            RuneError::new(
                error.code(),
                format!(
                    "session `{}` is saved up to event {seq}, and {} takes no more: {error}",
                    self.id, self.dir
                ),
            )
            .with_hint("make room on that disk, or allow writing there, before you go on")
        })
    }

    fn append_batch(
        &self,
        events: impl IntoIterator<Item = SessionEvent>,
        durable: bool,
    ) -> Result<AppendReport> {
        let mut projection = self.projection.borrow_mut();
        let mut staged = projection.clone();
        let mut bytes = Vec::new();
        let mut boundary = None;
        for mut event in events {
            boundary = Turn::of(&event).or(boundary);
            mask_typed(&mut event);
            let seq = EventSeq(staged.last_seq).next();
            let timestamp_ms = event::now_millis().max(staged.last_ms);
            let frame = EventFrame::new(seq, timestamp_ms, event);
            let mut line = frame.encode()?.into_bytes();
            line.push(b'\n');
            event::check_log_capacity(staged.log_bytes, line.len())?;
            staged.log_bytes = staged.log_bytes.saturating_add(line.len() as u64);
            staged.add(&frame);
            bytes.extend_from_slice(&line);
        }
        let seq = EventSeq(staged.last_seq);
        if bytes.is_empty() {
            return Ok(AppendReport {
                seq,
                metadata_warning: None,
            });
        }

        // Said before a turn is in the log and after it has ended there, so a
        // reader never finds an open turn that nobody claims.
        if boundary == Some(Turn::Begins) {
            self.activity.follow(Turn::Begins);
        }
        let file = &self.log;
        if let Err(error) = (&*file).write_all(&bytes) {
            // What fitted of it would stand in the middle of the log.
            if let Ok(log) = OpenOptions::new().write(true).open(self.events_path()) {
                let _ = log.set_len(projection.log_bytes);
            }
            return Err(not_written(&self.dir, error.into()));
        }
        if boundary == Some(Turn::Ended) {
            self.activity.follow(Turn::Ended);
        }
        if !durable {
            *projection = staged;
            return Ok(AppendReport {
                seq,
                metadata_warning: None,
            });
        }
        file.sync_data()
            .map_err(|error| not_written(&self.dir, error.into()))?;
        *projection = staged;

        // Refreshed after every durable append. Until replacement completes,
        // readers can still see the previous complete projection.
        let metadata_warning = self.metadata_warning(&projection, seq);
        Ok(AppendReport {
            seq,
            metadata_warning,
        })
    }

    /// Rewrites `session.json` from the event log on disk.
    ///
    /// Deleting the projection is always recoverable: it holds nothing that is
    /// not in the log.
    pub fn rebuild_metadata(&self) -> Result<()> {
        self.projection.borrow().save(&self.dir, true)
    }

    /// Reads this session without taking the lock.
    pub fn read(&self) -> Result<SessionState> {
        load_read_only(&self.dir)
    }
}

impl Drop for SessionStore {
    fn drop(&mut self) {
        // Clear diagnostics while we still own the lock. After unlock, another
        // writer can acquire it and record its identity, which must survive our
        // drop. Closing the handle also releases the lock if unlock fails.
        if !self.activity.close() {
            let _ = paths::write_private(&self.dir.join(HOLDER_FILE), "");
        }
        let _ = self.lock.unlock();
        #[cfg(test)]
        if let Some(after_unlock) = tests::AFTER_UNLOCK.with_borrow_mut(Option::take) {
            after_unlock();
        }
    }
}

/// Replaces the secrets in what the user wrote, exactly as the conversation
/// does, so a resumed session sends what was sent. Tool output arrives masked,
/// and what the model wrote is kept as it wrote it.
fn mask_typed(event: &mut SessionEvent) {
    match event {
        SessionEvent::UserMessage { text }
        | SessionEvent::Typed { text }
        | SessionEvent::HarnessNote { text, .. }
        | SessionEvent::TitleSet { title: text }
        | SessionEvent::ObjectiveSet { objective: text }
        | SessionEvent::ObjectiveBudgetSet {
            objective: text, ..
        } => rune_core::secrets::mask_typed_in(text),
        _ => {}
    }
}

/// Reads a session directory without taking the writer lock.
///
/// Returns the last durable boundary, which is where a concurrent writer may or
/// may not have landed. A torn final frame is dropped and reported in
/// `truncated_at`; any other defect fails, because reading a damaged log as a
/// shorter conversation would be a silent loss.
pub fn load_read_only(dir: &Utf8Path) -> Result<SessionState> {
    Ok(read_whole(dir)?.0)
}

/// Reads the whole log of a session, and tells what it adds up to.
fn read_whole(dir: &Utf8Path) -> Result<(SessionState, Metadata)> {
    let mut events = Vec::new();
    let (metadata, torn) = follow_whole(dir, &mut |frame| events.push(frame))?;
    let state = SessionState {
        id: metadata.id,
        events,
        turns: metadata.turns,
        usage: metadata.usage,
        title: metadata.title.clone(),
        workspace: metadata.workspace.clone(),
        parent: metadata.parent.clone(),
        truncated_at: torn.then_some(metadata.log_bytes),
    };
    Ok((state, metadata))
}

/// Reads the whole log of a session, hands each frame to `each`, and tells what it
/// adds up to and whether a torn frame ends it.
fn follow_whole(dir: &Utf8Path, each: &mut dyn FnMut(EventFrame)) -> Result<(Metadata, bool)> {
    let mut metadata = Metadata::new(id_from_dir(dir)?);
    let (end, torn) = event::follow_log(&dir.join(EVENTS_FILE), &mut |frame| {
        metadata.add(&frame);
        each(frame);
    })
    .map_err(|error| match error.code() {
        ErrorCode::CorruptRecord => {
            let hint = recover_hint(&metadata.id);
            error.with_hint(hint)
        }
        _ => error,
    })?;
    metadata.log_bytes = end;
    Ok((metadata, torn))
}

/// What helps with a session whose log is damaged.
#[must_use]
pub fn recover_hint(id: &SessionId) -> String {
    format!("`rune session recover {id}` saves what can be read as a new session")
}

/// What the readable part of a damaged log tells of its session, for a list.
pub(crate) fn damaged_metadata(dir: &Utf8Path) -> Result<Metadata> {
    let mut metadata = Metadata::new(id_from_dir(dir)?);
    for (frame, _) in event::readable(&dir.join(EVENTS_FILE))? {
        metadata.add(&frame);
    }
    Ok(metadata)
}

/// Tells what a session's log adds up to, from `session.json` where it can.
///
/// Where that cannot be relied on the log is read whole, and the file is written
/// for the next time, unless a process has the session open and writes it itself.
/// Fails where [`load_read_only`] does.
pub fn read_metadata(dir: &Utf8Path) -> Result<Metadata> {
    saved_metadata(dir).map_or_else(|| make_metadata(dir), Ok)
}

/// Reads the whole log and writes `session.json` from it if nobody else does.
fn make_metadata(dir: &Utf8Path) -> Result<Metadata> {
    let dated = log_date(dir);
    let metadata = follow_whole(dir, &mut drop)?.0;
    keep(&metadata, dated, dir);
    Ok(metadata)
}

/// When the log of a session was last written, by the clock of that time.
fn log_date(dir: &Utf8Path) -> Option<SystemTime> {
    std::fs::metadata(dir.join(EVENTS_FILE))
        .and_then(|log| log.modified())
        .ok()
}

/// Writes what a reader found out for the next one, unless a process has the
/// session open and writes it itself. Failing costs the next one time. `dated` is
/// the date of the log before it was read.
///
/// Two that replace a file at once can fail on Windows, and a writer must not. It
/// waits for the lock this holds a moment, which is a shared one: nobody who looks
/// for a writer then takes a reader for one. If a writer came and went since the log
/// was read, this describes the beginning of what is there now, which is as good. It
/// is not worth waiting for the disk: a file that is not whole is not relied on.
fn keep(metadata: &Metadata, dated: Option<SystemTime>, dir: &Utf8Path) {
    // A session without a log is new or being removed.
    let there = || dir.join(EVENTS_FILE).exists();
    if there()
        && ensure_lock_file(dir).is_ok()
        && let Ok(lock) = OpenOptions::new().write(true).open(dir.join(LOCK_FILE))
        && lock.try_lock_shared().is_ok()
        && there()
        && metadata.save(dir, false).is_ok()
        // With the clock set back the log is dated later than anything written now,
        // and would be read again each time.
        && let Some(dated) = dated.filter(|dated| *dated > SystemTime::now())
        && let Ok(file) = OpenOptions::new().write(true).open(dir.join(METADATA_FILE))
    {
        let _ = file.set_modified(dated);
    }
}

/// What `session.json` says of a log, with what was written to the log since, or
/// `None` when only the whole log can tell.
///
/// A log only grows. So the file still describes the beginning of a longer one,
/// if a frame ends there and the next in order follows. One as long as described
/// is unchanged if it was not written to later than the file.
#[must_use]
pub fn saved_metadata(dir: &Utf8Path) -> Option<Metadata> {
    let id = id_from_dir(dir).ok()?;
    // Read before the log is looked at: what is written meanwhile makes this
    // look older than it is, which costs time and nothing else.
    let mut file = File::open(dir.join(METADATA_FILE)).ok()?;
    let written = file.metadata().ok()?.modified().ok()?;
    let mut text = Vec::new();
    file.read_to_end(&mut text).ok()?;
    let mut saved: Metadata = serde_json::from_slice(&text).ok()?;
    if saved.schema != METADATA_VERSION || saved.id != id {
        return None;
    }
    let path = dir.join(EVENTS_FILE);
    let log = event::log_file(&path, MAX_LOG_BYTES).ok()??;
    if log.len() == saved.log_bytes {
        return (log.modified().ok()? <= written).then_some(saved);
    }
    if log.len() < saved.log_bytes || saved.log_bytes == 0 {
        return None;
    }
    let dated = log.modified().ok();
    let next = EventSeq(saved.last_seq).next();
    let from = saved.log_bytes;
    saved.log_bytes = event::follow_on(&path, from, next, &mut |frame| saved.add(&frame))?;
    if saved.log_bytes.saturating_sub(from) > LONG_TAIL {
        keep(&saved, dated, dir);
    }
    Some(saved)
}

/// Writes a complete event log atomically, replacing any existing one.
///
/// The content is staged beside the log and renamed over it, so a crash during
/// a rewrite leaves either the old log or the new one, never a mixture. Used by
/// recovery, which must never leave a half-written log behind.
pub fn write_log_atomic(dir: &Utf8Path, frames: &[EventFrame]) -> Result<()> {
    let target = dir.join(EVENTS_FILE);
    let temp = dir.join(format!("{EVENTS_FILE}.rewrite"));

    let mut text = String::new();
    for frame in frames {
        text.push_str(&frame.encode()?);
        text.push('\n');
    }
    event::check_log_capacity(0, text.len())?;

    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(paths::FILE_MODE);
    }
    {
        let mut file = options.open(&temp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
    }
    std::fs::rename(&temp, &target)?;
    // It told of the log before. One of the same size, written in the same step of the
    // clock, would be taken for that.
    let _ = std::fs::remove_file(dir.join(METADATA_FILE));
    Ok(())
}

/// Creates the lock file if it is absent.
///
/// Separate from [`acquire_lock`] so a caller can prepare a session directory
/// before any writer exists.
pub fn ensure_lock_file(dir: &Utf8Path) -> Result<()> {
    let path = dir.join(LOCK_FILE);
    if path.exists() {
        return Ok(());
    }
    paths::write_private(&path, "")
}

/// Takes the advisory writer lock, waiting at most `deadline_ms`.
fn acquire_lock(
    dir: &Utf8Path,
    id: &SessionId,
    deadline_ms: u64,
) -> Result<(File, Option<LockHolder>, Activity)> {
    ensure_lock_file(dir)?;
    let path = dir.join(LOCK_FILE);

    let meta = std::fs::symlink_metadata(&path)?;
    if meta.file_type().is_symlink() {
        return Err(RuneError::new(
            ErrorCode::UnsafePath,
            format!("`{path}` is a symbolic link"),
        )
        .with_hint("the writer lock must be a real file"));
    }

    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(paths::FILE_MODE);
    }
    let file = options.open(&path)?;

    let started = Instant::now();
    let deadline = Duration::from_millis(deadline_ms);
    loop {
        match file.try_lock() {
            Ok(()) => {
                // Read before it is overwritten: a record a clean exit did not
                // clear names a writer that died holding the lock.
                let left = std::fs::read_to_string(dir.join(HOLDER_FILE))
                    .ok()
                    .and_then(|text| serde_json::from_str::<Record>(&text).ok())
                    .filter(|record| !record.is_last_word())
                    .map(|record| record.holder)
                    .filter(|holder| holder.pid != std::process::id());
                let activity = record_holder(dir)?;
                return Ok((file, left, activity));
            }
            Err(TryLockError::WouldBlock) => {
                let elapsed = started.elapsed();
                if elapsed >= deadline {
                    return Err(locked_error(dir, id));
                }
                let remaining = deadline.saturating_sub(elapsed);
                std::thread::sleep(remaining.min(Duration::from_millis(LOCK_POLL_MS)));
            }
            Err(TryLockError::Error(err)) => return Err(err.into()),
        }
    }
}

/// Writes the holder record beside the lock file.
///
/// Best effort, and deliberately so: the record is diagnostic text, while the
/// lock itself is held by the operating system. Only one writer exists at a
/// time. Both recording and clearing happen with the lock held, so an old
/// writer cannot erase its successor's record. Readers can briefly observe an
/// empty record during acquisition or release.
fn record_holder(dir: &Utf8Path) -> Result<Activity> {
    let record = Record::new(LockHolder {
        pid: std::process::id(),
        host: std::env::var("HOSTNAME")
            .ok()
            .or_else(|| std::env::var("HOST").ok())
            .filter(|value| !value.is_empty()),
        since_ms: event::now_millis(),
    });
    paths::write_private(&dir.join(HOLDER_FILE), &record.encode().unwrap_or_default())?;
    Ok(Activity::open(dir, record))
}

/// Deletes a session and the children its turns started. One that a process has
/// open stays; one that is not there is no error.
///
/// # Errors
///
/// Fails when the session is open, or its files cannot be removed.
pub fn delete(paths: &Paths, id: &SessionId) -> Result<()> {
    let dir = paths.session_dir(id);
    if !dir.is_dir() {
        return Ok(());
    }
    // Only a session that had a turn has children.
    let had_turns = read_metadata(&dir)
        .or_else(|_| damaged_metadata(&dir))
        .is_ok_and(|metadata| metadata.turns > 0);
    remove(&dir, id)?;
    if !had_turns {
        return Ok(());
    }
    for entry in std::fs::read_dir(paths.sessions_dir())?.flatten() {
        let Ok(child) = Utf8PathBuf::from_path_buf(entry.path()) else {
            continue;
        };
        let parent = read_metadata(&child).ok().and_then(|child| child.parent);
        if parent.as_deref() == Some(id.as_str())
            && let Ok(id) = id_from_dir(&child)
        {
            remove(&child, &id)?;
        }
    }
    Ok(())
}

/// Removes a session directory nobody writes to.
fn remove(dir: &Utf8Path, id: &SessionId) -> Result<()> {
    let (lock, _, activity) = acquire_lock(dir, id, REMOVE_WAIT_MS)?;
    // The log first, while the lock is held: without it there is no session.
    std::fs::remove_file(dir.join(EVENTS_FILE)).or_else(|err| match err.kind() {
        std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(err),
    })?;
    // Windows keeps a directory that holds an open file.
    activity.close();
    drop(lock);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

/// Says where something could not be written. An error of the system alone names no
/// place.
fn not_written(dir: &Utf8Path, error: RuneError) -> RuneError {
    if !error.is_from_io() {
        return error;
    }
    RuneError::new(
        error.code(),
        format!("{dir} takes no more: {}", error.message()),
    )
    .with_hint("make room on that disk, or allow writing there; `rune -c` then goes on")
}

/// Builds the error reported when the writer lock cannot be taken.
fn locked_error(dir: &Utf8Path, id: &SessionId) -> RuneError {
    let holder = std::fs::read_to_string(dir.join(HOLDER_FILE))
        .ok()
        .and_then(|text| serde_json::from_str::<LockHolder>(&text).ok());

    let by = match &holder {
        Some(holder) => match &holder.host {
            Some(host) => format!("pid {} on {host}", holder.pid),
            None => format!("pid {}", holder.pid),
        },
        None => "another process".to_owned(),
    };

    RuneError::new(
        ErrorCode::Locked,
        format!("session `{id}` is open elsewhere, in {by}, directory {dir}"),
    )
    .with_observed(holder.map_or_else(|| "unknown".to_owned(), |holder| holder.pid.to_string()))
    .with_hint("go on there or close it; `rune` alone starts a new conversation")
}

/// Returns the session identifier encoded in a directory name.
fn id_from_dir(dir: &Utf8Path) -> Result<SessionId> {
    let name = dir.file_name().ok_or_else(|| {
        RuneError::invalid_field("session_dir", format!("`{dir}` has no final component"))
    })?;
    SessionId::from_str(name).map_err(|_| {
        RuneError::invalid_field(
            "session_id",
            format!("`{name}` is not a session identifier"),
        )
        .with_observed(name.to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{LogRead, read_log};

    std::thread_local! {
        /// Forces a handoff immediately after unlock, before drop continues.
        pub(super) static AFTER_UNLOCK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            std::cell::RefCell::new(None);
    }

    /// Builds paths rooted entirely inside the temporary directory.
    ///
    /// Every root is set explicitly: a relative default would resolve against
    /// the workspace and make two test binaries fight over the same directory.
    fn paths_for(root: &tempfile::TempDir) -> Paths {
        let base =
            |name: &str| Utf8PathBuf::from_path_buf(root.path().join(name)).expect("utf8 path");
        Paths {
            config_root: base("config"),
            state_root: base("state"),
            data_root: base("data"),
        }
    }

    fn store_in(root: &tempfile::TempDir) -> (Paths, SessionStore) {
        let paths = paths_for(root);
        let id = SessionId::from_str("sessionaaaaa").expect("id");
        let store = SessionStore::create(&paths, &id).expect("create");
        (paths, store)
    }

    fn user(text: &str) -> SessionEvent {
        SessionEvent::UserMessage {
            text: text.to_owned(),
        }
    }

    #[test]
    fn deleting_a_session_takes_its_children_and_leaves_one_that_is_open() {
        let root = tempfile::tempdir().expect("temp");
        let (paths, parent) = store_in(&root);
        let id = parent.id();
        parent
            .append(SessionEvent::TurnStarted { turn: 1 })
            .expect("turn");
        let other = |of: Option<&SessionId>| {
            let id = SessionId::generate();
            let store = SessionStore::create(&paths, &id).expect("create");
            if let Some(parent) = of {
                store
                    .append(SessionEvent::ChildOf {
                        parent: parent.to_string(),
                    })
                    .expect("child");
            }
            id
        };
        let (child, stranger) = (other(Some(&id)), other(None));
        let there = |id: &SessionId| paths.session_dir(id).exists();

        delete(&paths, &id).expect_err("a process has it open");
        assert!(there(&id) && there(&child));
        drop(parent);
        delete(&paths, &id).expect("deleted");
        assert!(!there(&id) && !there(&child) && there(&stranger));
        delete(&paths, &id).expect("it is gone already");
    }

    #[test]
    fn creating_a_session_makes_a_private_directory() {
        let root = tempfile::tempdir().expect("tempdir");
        let (paths, store) = store_in(&root);

        let dir = paths.session_dir(&store.id());
        assert!(dir.is_dir());
        assert_eq!(store.dir(), dir.as_path());
        assert!(store.events_path().is_file());
        assert!(store.metadata_path().is_file());
        assert!(dir.join(LOCK_FILE).is_file());
        assert_eq!(store.next_seq(), EventSeq::FIRST);
        assert_eq!(store.turns(), 0);
        assert_eq!(store.usage(), UsageTotal::default());
        assert_eq!(store.title(), None);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dir)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700);
            for name in [EVENTS_FILE, METADATA_FILE, LOCK_FILE] {
                let mode = std::fs::metadata(dir.join(name))
                    .expect("metadata")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o600, "{name} was {mode:o}");
            }
        }
    }

    #[test]
    fn creating_over_an_existing_log_is_refused() {
        let root = tempfile::tempdir().expect("tempdir");
        let (paths, store) = store_in(&root);
        store.append(user("hello")).expect("append");

        let err = SessionStore::create(&paths, &store.id()).expect_err("refused");
        assert_eq!(err.code(), ErrorCode::AlreadyExists);
    }

    #[test]
    fn an_appended_log_re_reads_identically() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);

        let events = [
            SessionEvent::TurnStarted { turn: 1 },
            user("first"),
            SessionEvent::AssistantMessage {
                turn: 1,
                text: "answer".to_owned(),
            },
            SessionEvent::UsageRecorded {
                input_tokens: 12,
                output_tokens: 4,
            },
            SessionEvent::TitleSet {
                title: "a title".to_owned(),
            },
        ];
        for (index, event) in events.iter().enumerate() {
            let report = store.append(event.clone()).expect("append");
            assert!(report.metadata_warning.is_none());
            let seq = report.seq;
            assert_eq!(
                seq,
                EventSeq(u64::try_from(index).unwrap_or(0).saturating_add(1))
            );
        }

        let read = store.read().expect("read");
        assert_eq!(read.events.len(), events.len());
        for (frame, event) in read.events.iter().zip(events.iter()) {
            assert_eq!(&frame.event, event);
        }
        assert_eq!(read.turns, 1);
        assert_eq!(read.usage.input_tokens, 12);
        assert_eq!(read.usage.output_tokens, 4);
        assert_eq!(read.title.as_deref(), Some("a title"));
        assert_eq!(read.truncated_at, None);

        let from_disk = read_log(&store.events_path()).expect("read log");
        assert_eq!(
            from_disk,
            LogRead {
                events: read.events,
                truncated_at: None
            }
        );
    }

    #[test]
    fn an_export_is_written_in_large_pieces() {
        #[derive(Default)]
        struct Pieces(usize, Vec<u8>);
        impl Write for Pieces {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0 += 1;
                self.1.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);
        for at in 0..100 {
            store.append(user(&format!("said {at}"))).expect("append");
        }
        let mut pieces = Pieces::default();
        let read = store.read().expect("read");
        read.export_jsonl(&mut pieces).expect("exported");
        assert_eq!(pieces.1, std::fs::read(store.events_path()).expect("log"));
        assert!(pieces.0 < 10, "{} writes for 100 lines", pieces.0);
    }

    #[test]
    fn a_batch_appends_like_single_events_and_refreshes_metadata_once() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);
        store.append(user("before")).expect("append");
        let events = vec![
            SessionEvent::TurnStarted { turn: 1 },
            user("first"),
            SessionEvent::UsageRecorded {
                input_tokens: 12,
                output_tokens: 4,
            },
            SessionEvent::TitleSet {
                title: "a title".to_owned(),
            },
        ];
        let report = store.append_all(events.clone()).expect("batch");
        assert!(report.metadata_warning.is_none());
        assert_eq!(report.seq, EventSeq(5));
        assert_eq!(store.next_seq(), EventSeq(6));

        let read = store.read().expect("read");
        assert_eq!(read.events.len(), 5);
        for (frame, event) in read.events[1..].iter().zip(events.iter()) {
            assert_eq!(&frame.event, event);
        }
        let seqs: Vec<u64> = read.events.iter().map(|frame| frame.seq.0).collect();
        assert_eq!(seqs, [1, 2, 3, 4, 5]);
        assert_eq!(read.turns, 1);
        assert_eq!(read.usage.input_tokens, 12);
        assert_eq!(read.title.as_deref(), Some("a title"));
        let metadata = std::fs::read_to_string(store.metadata_path()).expect("metadata");
        assert!(metadata.contains("\"events\": 5"), "{metadata}");

        // An empty batch writes nothing.
        let report = store.append_all(Vec::new()).expect("empty batch");
        assert_eq!(report.seq, EventSeq(5));
        assert_eq!(store.read().expect("read").events.len(), 5);
    }

    #[test]
    fn a_batch_over_the_log_limit_writes_none_of_it() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);
        store.append(user("kept")).expect("append");
        let before = std::fs::read(store.events_path()).expect("log");
        // Room for one more small event, not two.
        store.projection.borrow_mut().log_bytes = MAX_LOG_BYTES - 150;
        let err = store
            .append_all([user("one"), user("two")])
            .expect_err("over the limit");
        assert_eq!(err.detail().invariant.as_deref(), Some("log_size"));
        assert_eq!(std::fs::read(store.events_path()).expect("log"), before);
        assert_eq!(store.next_seq(), EventSeq(2));
        store
            .append(user("one"))
            .expect("a single event still fits");
    }

    #[test]
    fn a_reader_sees_an_appended_event_without_the_lock() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);

        let reader = store.read().expect("read while locked");
        assert!(reader.is_empty());
        store
            .append(user("written while the reader ran"))
            .expect("append");
        let after = load_read_only(store.dir()).expect("read while locked");
        assert_eq!(after.len(), 1);
        assert_eq!(after.turns, 0);
    }

    #[test]
    fn appending_never_rewrites_earlier_bytes() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);

        store.append(user("one")).expect("append");
        let first = std::fs::read(store.events_path()).expect("read");
        store.append(user("two")).expect("append");
        let both = std::fs::read(store.events_path()).expect("read");

        assert!(both.starts_with(&first));
        assert!(both.len() > first.len());
        let line = store.read().expect("read").events[0]
            .encode()
            .expect("encode");
        assert_eq!(&both[..first.len()], format!("{line}\n").as_bytes());
    }

    #[test]
    fn timestamps_do_not_go_backwards_when_the_clock_does() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);

        store.append(user("one")).expect("append");
        {
            let mut projection = store.projection.borrow_mut();
            projection.last_ms = u64::MAX;
        }
        store.append(user("two")).expect("append");

        let read = store.read().expect("read");
        assert_eq!(read.events[1].timestamp_ms, u64::MAX);
    }

    #[test]
    fn deleting_the_derived_metadata_rebuilds_byte_identically() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);
        store
            .append(SessionEvent::TurnStarted { turn: 1 })
            .expect("append");
        store.append(user("hello")).expect("append");
        store
            .append(SessionEvent::TitleSet {
                title: "t".to_owned(),
            })
            .expect("append");

        let before = std::fs::read(store.metadata_path()).expect("read");
        std::fs::remove_file(store.metadata_path()).expect("remove");
        assert!(!store.metadata_path().exists());

        store.rebuild_metadata().expect("rebuild");
        let after = std::fs::read(store.metadata_path()).expect("read");
        assert_eq!(before, after);
        assert_eq!(
            serde_json::from_slice::<Metadata>(&after).expect("parse"),
            store.metadata()
        );
    }

    /// How many logs `read` reads whole, and what it returns.
    fn counted<T>(read: impl FnOnce() -> T) -> (usize, T) {
        let before = event::logs_read();
        let out = read();
        (event::logs_read().saturating_sub(before), out)
    }

    /// What the log alone says.
    fn truth(dir: &Utf8Path) -> Metadata {
        read_whole(dir).expect("log").1
    }

    #[test]
    fn metadata_follows_the_log_without_reading_it() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);
        let events = [
            SessionEvent::WorkspaceSet {
                workspace: "/work/rune".to_owned(),
            },
            SessionEvent::ModelSet(event::Choice {
                model: "m".to_owned(),
                effort: rune_core::config::Effort::High,
                provider: None,
                mode: None,
                planning: false,
                spend_limit: None,
            }),
            user(&"long ".repeat(1_000)),
            SessionEvent::TurnStarted { turn: 1 },
            SessionEvent::AssistantMessage {
                turn: 1,
                text: "answer".to_owned(),
            },
            SessionEvent::ToolResult {
                call_id: "c".to_owned(),
                ok: true,
                output: "read".to_owned(),
            },
            SessionEvent::UsageRecorded {
                input_tokens: 7,
                output_tokens: 2,
            },
            SessionEvent::TitleSet {
                title: "t".to_owned(),
            },
            SessionEvent::ChildOf {
                parent: "sessionbbbbb".to_owned(),
            },
            SessionEvent::TurnFailed {
                turn: 1,
                code: ErrorCode::TransportFailure,
                message: "no answer".to_owned(),
            },
        ];
        // Written the two ways there are: only the first tells `session.json`.
        for (at, event) in events.iter().enumerate() {
            if at % 2 == 0 {
                store.append(event.clone()).expect("append");
            } else {
                store.append_unsynced([event.clone()]).expect("append");
            }
            let (read, told) = counted(|| read_metadata(store.dir()).expect("metadata"));
            assert_eq!(read, 0, "logs read after event {at}");
            assert_eq!(told, truth(store.dir()), "after event {at}");
            assert_eq!(told, store.metadata());
        }
        let told = truth(store.dir());
        assert_eq!(told.ending, Ending::Failed("no answer".to_owned()));
        assert_eq!(told.workspace.as_deref(), Some("/work/rune"));
        let kept = told.first_prompt.expect("prompt");
        assert_eq!(kept.chars().count(), FIRST_PROMPT_CHARS);

        // A crash in the middle of a line that metadata does not tell of.
        store.append_unsynced([user("whole")]).expect("append");
        let mut log = OpenOptions::new()
            .append(true)
            .open(store.events_path())
            .expect("log");
        log.write_all(b"{\"schema\":1,\"seq\":12,\"time")
            .expect("torn");
        let (read, told) = counted(|| read_metadata(store.dir()).expect("metadata"));
        assert_eq!((read, told.events), (0, 11));
        assert_eq!(told, truth(store.dir()));
    }

    #[test]
    fn a_long_end_that_a_killed_run_left_is_read_once() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);
        let dir = store.dir().to_path_buf();
        store.append(user("before")).expect("append");
        let long = user(&"x".repeat(100_000));
        store.append_unsynced([long]).expect("append");
        let told = || {
            let text = std::fs::read(dir.join(METADATA_FILE)).expect("metadata");
            serde_json::from_slice::<Metadata>(&text).expect("json")
        };
        // The writer that has it open tells of it in its own time.
        assert_eq!(read_metadata(&dir).expect("metadata").events, 2);
        assert_eq!(told().events, 1);
        drop(store);
        assert_eq!(read_metadata(&dir).expect("metadata").events, 2);
        assert_eq!(told(), truth(&dir));
    }

    #[test]
    fn metadata_that_does_not_fit_its_log_is_made_again_once() {
        let root = tempfile::tempdir().expect("tempdir");
        let (paths, store) = store_in(&root);
        for title in ["one", "two"] {
            let title = title.to_owned();
            store
                .append(SessionEvent::TitleSet { title })
                .expect("append");
        }
        let dir = store.dir().to_path_buf();
        let own = std::fs::read_to_string(store.metadata_path()).expect("metadata");
        let log = std::fs::read_to_string(store.events_path()).expect("log");
        drop(store);
        let other = SessionStore::create(&paths, &SessionId::generate()).expect("create");
        other.append(user("someone else")).expect("append");
        let others = std::fs::read_to_string(other.metadata_path()).expect("metadata");
        // What an earlier version writes ends with the title.
        let at = own.find(",\n  \"log_bytes\"").expect("a field of today");
        let earlier = format!("{}\n}}\n", &own[..at]);
        serde_json::from_str::<serde_json::Value>(&earlier).expect("still json");
        let longer = own.replace(
            &format!("\"log_bytes\": {}", log.len()),
            &format!("\"log_bytes\": {}", log.len() + 1),
        );
        // Ends in the middle of a line.
        let within = own.replace(
            &format!("\"log_bytes\": {}", log.len()),
            &format!("\"log_bytes\": {}", log.len() - 1),
        );
        let newer = own.replace("\"schema\": 1", "\"schema\": 2");
        for (name, text) in [
            ("missing", None),
            ("empty", Some(String::new())),
            ("cut off", Some(own[..own.len() / 2].to_owned())),
            ("of an earlier version", Some(earlier)),
            ("of another session", Some(others)),
            ("of a longer log", Some(longer)),
            ("of a part of a line", Some(within)),
            ("of a later version", Some(newer)),
        ] {
            let path = dir.join(METADATA_FILE);
            match text {
                Some(text) => std::fs::write(&path, text).expect("write"),
                None => std::fs::remove_file(&path).expect("remove"),
            }
            assert_eq!(saved_metadata(&dir), None, "{name}");
            let (read, told) = counted(|| read_metadata(&dir).expect("metadata"));
            assert_eq!((read, told.title.as_deref()), (1, Some("two")), "{name}");
            let (read, told) = counted(|| read_metadata(&dir).expect("metadata"));
            assert_eq!((read, told.title.as_deref()), (0, Some("two")), "{name}");
        }

        // Another log of the same size, written later than the metadata, and later
        // than it is by the clock now.
        let events = dir.join(EVENTS_FILE);
        std::fs::write(&events, log.replace("two", "six")).expect("rewrite");
        let later = SystemTime::now() + Duration::from_secs(5);
        let file = File::options().write(true).open(&events).expect("log");
        file.set_modified(later).expect("time");
        assert_eq!(
            read_metadata(&dir).expect("metadata").title.as_deref(),
            Some("six")
        );
        let (read, told) = counted(|| read_metadata(&dir).expect("metadata"));
        assert_eq!((read, told.title.as_deref()), (0, Some("six")));
    }

    #[test]
    fn a_log_rewritten_at_once_with_the_same_size_is_read_again() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);
        let dir = store.dir().to_path_buf();
        drop(store);
        for title in ["one", "two", "six", "ten"] {
            let event = SessionEvent::TitleSet {
                title: title.to_owned(),
            };
            write_log_atomic(&dir, &[EventFrame::new(EventSeq(1), 1, event)]).expect("log");
            let told = read_metadata(&dir).expect("metadata");
            assert_eq!(told.title.as_deref(), Some(title));
        }
    }

    #[test]
    fn a_key_in_an_old_log_is_not_copied_beside_it() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);
        let dir = store.dir().to_path_buf();
        drop(store);
        // As a version wrote it that did not mask what is typed. Cut where the text
        // is, half of the key would be left.
        let key = format!("ghp_{}", "a1B2c3D4e5F6".repeat(3));
        let text = format!("{}{key}", "x ".repeat((FIRST_PROMPT_CHARS - 20) / 2));
        let title = format!("use {key}");
        let frames: Vec<EventFrame> = [user(&text), SessionEvent::TitleSet { title }]
            .into_iter()
            .zip(1..)
            .map(|(event, seq)| EventFrame::new(EventSeq(seq), 1, event))
            .collect();
        write_log_atomic(&dir, &frames).expect("log");
        let told = read_metadata(&dir).expect("metadata");
        assert!(told.first_prompt.expect("prompt").starts_with("x x"));
        let kept = std::fs::read_to_string(dir.join(METADATA_FILE)).expect("metadata");
        assert!(!kept.contains("ghp_a1B2"), "{kept}");
        assert!(kept.contains("\"title\": \"use "), "{kept}");
    }

    #[test]
    fn a_reader_that_writes_metadata_is_not_taken_for_a_writer() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);
        store.append(user("hello")).expect("append");
        let dir = store.dir().to_path_buf();
        drop(store);
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    make_metadata(&dir).expect("metadata");
                }
            });
            let open = (0..2_000).filter(|_| crate::live::is_open(&dir)).count();
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(open, 0, "times called open");
        });
    }

    #[test]
    fn readers_that_write_metadata_do_not_disturb_a_writer_or_each_other() {
        let root = tempfile::tempdir().expect("tempdir");
        let (paths, store) = store_in(&root);
        let dir = paths.session_dir(&store.id());
        drop(store);
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    let mut seen = 0;
                    let mut read: fn(&Utf8Path) -> Result<Metadata> = make_metadata;
                    while !done.load(std::sync::atomic::Ordering::Relaxed) {
                        let told = read(&dir).expect("metadata").events;
                        assert!(told >= seen, "{told} events after {seen}");
                        // After each step of the writer as if an earlier version had
                        // written the file. Once, as that is when a list writes it.
                        read = if told > seen {
                            make_metadata
                        } else {
                            read_metadata
                        };
                        seen = told;
                    }
                });
            }
            // Reported once the readers are let go, or they would run on.
            let written = std::panic::catch_unwind(|| {
                for turn in 1..=40 {
                    let store = SessionStore::open(&dir).expect("open");
                    let report = store
                        .append(SessionEvent::TurnStarted { turn })
                        .expect("append");
                    assert_eq!(report.metadata_warning, None);
                }
            });
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            written.expect("the writer was not disturbed");
        });
        assert_eq!(read_metadata(&dir).expect("metadata"), truth(&dir));
        assert_eq!(truth(&dir).turns, 40);
    }

    #[test]
    fn metadata_failure_reports_durable_events_and_allows_repair_without_retry() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);
        std::fs::remove_file(store.metadata_path()).expect("remove metadata");
        std::fs::create_dir(store.metadata_path()).expect("block replacement");

        let events = [
            SessionEvent::TurnStarted { turn: 1 },
            SessionEvent::UsageRecorded {
                input_tokens: 7,
                output_tokens: 2,
            },
            SessionEvent::TitleSet {
                title: "durable".to_owned(),
            },
        ];
        for (index, event) in events.iter().enumerate() {
            let report = store.append(event.clone()).expect("durable append");
            let seq = EventSeq((index as u64).saturating_add(1));
            assert_eq!(report.seq, seq);
            let warning = report.metadata_warning.expect("repair warning");
            assert!(
                warning
                    .message()
                    .contains(&format!("saved up to event {seq}"))
            );
            assert!(warning.message().contains(store.dir().as_str()));
            assert!(
                warning
                    .detail()
                    .hint
                    .as_deref()
                    .expect("hint")
                    .contains("make room")
            );
            let read = load_read_only(store.dir()).expect("replay despite metadata failure");
            assert_eq!(read.len(), index + 1);
            assert_eq!(read.events[index].event, *event);
            assert_eq!(read.last_seq(), Some(seq));
            assert_eq!(store.next_seq(), seq.next());
        }
        assert_eq!(store.turns(), 1);
        assert_eq!(store.usage().total(), 9);
        assert_eq!(store.title().as_deref(), Some("durable"));
        assert_eq!(store.metadata().events, 3);
        assert!(store.rebuild_metadata().is_err(), "repair remains fallible");

        let log = std::fs::read(store.events_path()).expect("durable log");
        std::fs::remove_dir(store.metadata_path()).expect("unblock replacement");
        store.rebuild_metadata().expect("repair metadata");
        assert_eq!(std::fs::read(store.events_path()).expect("log"), log);
        assert_eq!(
            serde_json::from_slice::<Metadata>(
                &std::fs::read(store.metadata_path()).expect("metadata")
            )
            .expect("parse metadata"),
            store.metadata()
        );
        let report = store
            .append(user("next event"))
            .expect("append after repair");
        assert_eq!(report.seq, EventSeq(4));
        assert!(report.metadata_warning.is_none());
        let dir = store.dir().to_owned();
        drop(store);
        let reopened = SessionStore::open(&dir).expect("reopen");
        assert_eq!(reopened.read().expect("read").len(), 4);
        assert_eq!(reopened.next_seq(), EventSeq(5));
    }

    #[test]
    fn event_write_failure_still_fails_without_advancing_the_projection() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, mut store) = store_in(&root);
        let before = std::fs::read(store.metadata_path()).expect("metadata");
        store.log = File::open(store.events_path()).expect("read-only log handle");

        store
            .append(user("cannot write"))
            .expect_err("append failed");
        assert_eq!(store.next_seq(), EventSeq::FIRST);
        assert_eq!(store.metadata().events, 0);
        assert!(store.read().expect("read").is_empty());
        assert_eq!(
            std::fs::read(store.metadata_path()).expect("metadata"),
            before
        );
    }

    #[test]
    fn metadata_survives_a_reopen() {
        let root = tempfile::tempdir().expect("tempdir");
        let id = SessionId::from_str("sessionaaaaa").expect("id");
        let paths = paths_for(&root);
        let dir = paths.session_dir(&id);
        {
            let store = SessionStore::create(&paths, &id).expect("create");
            store
                .append(SessionEvent::TurnStarted { turn: 1 })
                .expect("append");
            store
                .append(SessionEvent::UsageRecorded {
                    input_tokens: 7,
                    output_tokens: 2,
                })
                .expect("append");
            store.append(user("resumed")).expect("append");
            store
                .append(SessionEvent::TitleSet {
                    title: "kept".to_owned(),
                })
                .expect("append");
        }

        let reopened = SessionStore::open(&dir).expect("open");
        assert_eq!(reopened.next_seq(), EventSeq(5));
        assert_eq!(reopened.turns(), 1);
        assert_eq!(reopened.usage().input_tokens, 7);
        assert_eq!(reopened.title().as_deref(), Some("kept"));
        assert_eq!(
            reopened.append(user("after")).expect("append").seq,
            EventSeq(5)
        );
        assert_eq!(reopened.read().expect("read").len(), 5);
    }

    #[cfg(unix)]
    #[test]
    fn metadata_replacement_preserves_an_open_readers_complete_projection() {
        use std::io::Read;

        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);
        for title in ["a long title 🦀".repeat(1024), "short".to_owned()] {
            let before = std::fs::read(store.metadata_path()).expect("old metadata");
            let mut reader = File::open(store.metadata_path()).expect("open reader");

            store
                .append(SessionEvent::TitleSet { title })
                .expect("append");

            let mut retained = Vec::new();
            reader.read_to_end(&mut retained).expect("read old handle");
            assert_eq!(retained, before, "an existing reader retains the old file");
            let after = std::fs::read(store.metadata_path()).expect("new metadata");
            assert_ne!(after, before);
            assert_eq!(
                serde_json::from_slice::<Metadata>(&after).expect("complete new metadata"),
                store.metadata()
            );
            assert!(after.ends_with(b"\n"));
        }
    }

    #[test]
    fn a_second_writer_fails_naming_the_session_and_the_holder() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);

        let err = SessionStore::open_with_deadline(store.dir(), 0).expect_err("locked");
        assert_eq!(err.code(), ErrorCode::Locked);
        assert_eq!(err.field(), None);
        assert!(
            err.message().contains(store.id().as_str()),
            "{}",
            err.message()
        );
        assert!(
            err.message().contains(&std::process::id().to_string()),
            "{}",
            err.message()
        );
        assert!(err.detail().hint.is_some());

        // The holder still works, and a reader still reads.
        assert_eq!(
            store.append(user("mine")).expect("append").seq,
            EventSeq::FIRST
        );
        assert_eq!(load_read_only(store.dir()).expect("read").len(), 1);
    }

    #[test]
    fn a_leftover_holder_record_is_reported_as_taken_over() {
        let root = tempfile::tempdir().expect("tempdir");
        let (paths, store) = store_in(&root);
        let dir = paths.session_dir(&store.id());
        store.append(user("first writer")).expect("append");
        drop(store);
        // A clean exit leaves the record empty: nothing was taken over.
        let clean = SessionStore::open_with_deadline(&dir, 0).expect("open");
        assert_eq!(clean.took_over(), None);
        drop(clean);
        // A writer that died left its record behind.
        let dead = LockHolder {
            pid: std::process::id().wrapping_add(1),
            host: Some("box".to_owned()),
            since_ms: 1,
        };
        paths::write_private(
            &dir.join(HOLDER_FILE),
            &serde_json::to_string(&dead).expect("json"),
        )
        .expect("record");
        let next = SessionStore::open_with_deadline(&dir, 0).expect("open");
        assert_eq!(next.took_over(), Some(&dead));
    }

    #[test]
    fn a_released_lock_clears_the_holder_and_admits_the_next_writer() {
        let root = tempfile::tempdir().expect("tempdir");
        let (paths, store) = store_in(&root);
        let dir = paths.session_dir(&store.id());
        store.append(user("first writer")).expect("append");
        let holder_path = dir.join(HOLDER_FILE);
        assert!(
            !std::fs::read_to_string(&holder_path)
                .expect("read")
                .is_empty()
        );
        drop(store);

        assert!(
            std::fs::read_to_string(&holder_path)
                .expect("read")
                .is_empty()
        );
        let next = SessionStore::open_with_deadline(&dir, 0).expect("open");
        assert_eq!(
            next.append(user("second writer")).expect("append").seq,
            EventSeq(2)
        );
    }

    #[test]
    fn releasing_an_old_owner_preserves_the_new_owners_holder_record() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);
        store.append(user("old owner")).expect("append");
        let dir = store.dir().to_path_buf();
        let next_owner = std::rc::Rc::new(std::cell::RefCell::new(None));
        let acquired = std::rc::Rc::clone(&next_owner);
        let next_dir = dir.clone();

        // Pause the old owner's drop after unlock until another thread takes
        // the lock and writes its record. Cleanup after unlock would erase it.
        AFTER_UNLOCK.with_borrow_mut(|hook| {
            *hook = Some(Box::new(move || {
                let next = std::thread::spawn(move || {
                    let next = SessionStore::open_with_deadline(&next_dir, 0)
                        .expect("new owner acquires the released lock");
                    let record = std::fs::read(next_dir.join(HOLDER_FILE)).expect("new record");
                    (next, record)
                })
                .join()
                .expect("new owner thread");
                *acquired.borrow_mut() = Some(next);
            }));
        });

        drop(store);

        let (next, record) = next_owner.borrow_mut().take().expect("new owner");
        let holder: LockHolder = serde_json::from_slice(&record).expect("valid holder record");
        assert_eq!(holder.pid, std::process::id());
        assert_eq!(
            std::fs::read(dir.join(HOLDER_FILE)).expect("preserved record"),
            record,
            "the old owner's drop must preserve the new owner's diagnostics"
        );
        let err = SessionStore::open_with_deadline(&dir, 0).expect_err("new owner holds lock");
        assert_eq!(err.code(), ErrorCode::Locked);
        assert!(err.message().contains(&holder.pid.to_string()));
        assert_eq!(
            next.append(user("new owner")).expect("append").seq,
            EventSeq(2)
        );
        assert_eq!(next.read().expect("read").len(), 2);
    }

    #[test]
    fn the_lock_deadline_is_bounded_and_reported() {
        assert_eq!(LOCK_DEADLINE_MS, 2_000);

        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);

        let started = Instant::now();
        let err = SessionStore::open_with_deadline(store.dir(), 60).expect_err("locked");
        let waited = started.elapsed();
        assert_eq!(err.code(), ErrorCode::Locked);
        assert!(waited >= Duration::from_millis(60), "waited {waited:?}");

        // A zero deadline attempts once and reports immediately.
        let started = Instant::now();
        SessionStore::open_with_deadline(store.dir(), 0).expect_err("locked");
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_reader_never_blocks_while_a_writer_appends() {
        let root = tempfile::tempdir().expect("tempdir");
        let (paths, store) = store_in(&root);
        let dir = paths.session_dir(&store.id());
        let expected = usize::try_from(200_u64).expect("count");

        // The reader holds no lock, so it makes progress the whole time the
        // writer runs and never observes the log going backwards.
        let reader = std::thread::spawn(move || {
            let started = Instant::now();
            let mut previous = 0_usize;
            let mut reads = 0_u64;
            while started.elapsed() < Duration::from_secs(30) {
                let state = load_read_only(&dir).expect("reader must not fail");
                assert!(
                    state.len() >= previous,
                    "reader saw {} events after {previous}",
                    state.len()
                );
                previous = state.len();
                reads = reads.saturating_add(1);
                if previous >= expected {
                    break;
                }
            }
            assert!(reads > 0, "reader never ran");
            previous
        });

        for index in 0..expected {
            store
                .append(user(&format!("event {index}")))
                .expect("append");
        }
        let seen = reader.join().expect("join");
        assert_eq!(seen, expected);
        assert_eq!(store.read().expect("read").len(), expected);
    }

    #[test]
    fn readers_of_a_partially_written_frame_see_the_last_durable_boundary() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);
        store.append(user("complete")).expect("append");

        let path = store.events_path();
        let complete = std::fs::read(&path).expect("read");
        let mut torn = complete.clone();
        torn.extend_from_slice(b"{\"schema\":1,\"seq\":2,\"timestamp_m");
        std::fs::write(&path, &torn).expect("write");

        let state = load_read_only(store.dir()).expect("read");
        assert_eq!(state.len(), 1);
        assert!(state.truncated_at.is_some());
        assert_eq!(
            state.truncated_at,
            Some(u64::try_from(complete.len()).expect("offset"))
        );
    }

    #[test]
    fn a_gapped_log_is_refused_by_the_store() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);
        store
            .append(SessionEvent::TurnStarted { turn: 1 })
            .expect("append");

        let path = store.events_path();
        let existing = std::fs::read_to_string(&path).expect("read");
        let gap = EventFrame::new(
            EventSeq(9),
            event::now_millis(),
            SessionEvent::UserMessage {
                text: "out of order".to_owned(),
            },
        )
        .encode()
        .expect("encode");
        std::fs::write(&path, format!("{existing}{gap}\n")).expect("write");

        let err = load_read_only(store.dir()).expect_err("refused");
        assert_eq!(err.code(), ErrorCode::CorruptRecord);
        assert!(err.message().contains("missing event 2"));

        // Opening validates the log too, once the writer that holds the lock
        // has released it.
        let dir = store.dir().to_path_buf();
        drop(store);
        let err = SessionStore::open_with_deadline(&dir, 0).expect_err("refused");
        assert_eq!(err.code(), ErrorCode::CorruptRecord);
        assert!(err.message().contains("missing event 2"));
    }

    #[test]
    fn a_directory_name_that_is_not_a_session_id_is_refused() {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = Utf8PathBuf::from_path_buf(root.path().join("not a session")).expect("utf8");
        std::fs::create_dir_all(&dir).expect("create");

        let err = load_read_only(&dir).expect_err("refused");
        assert_eq!(err.code(), ErrorCode::InvalidField);
        assert_eq!(err.field(), Some("session_id"));

        let err = SessionStore::open(&dir).expect_err("refused");
        assert_eq!(err.code(), ErrorCode::InvalidField);
    }

    #[test]
    fn a_rewrite_replaces_the_log_atomically() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);
        store
            .append(SessionEvent::TurnStarted { turn: 1 })
            .expect("append");

        let frames = vec![
            EventFrame::new(EventSeq(1), 5, user("kept")),
            EventFrame::new(EventSeq(2), 6, user("added")),
        ];
        write_log_atomic(store.dir(), &frames).expect("rewrite");

        let read = load_read_only(store.dir()).expect("read");
        assert_eq!(read.events, frames);
        assert!(!store.dir().join(format!("{EVENTS_FILE}.rewrite")).exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.events_path())
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn a_rewrite_past_the_log_cap_is_refused() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);
        let payload = "x".repeat(
            usize::try_from(MAX_LOG_BYTES)
                .expect("cap")
                .saturating_add(1),
        );
        let frames = vec![EventFrame::new(EventSeq(1), 5, user(&payload))];

        let err = write_log_atomic(store.dir(), &frames).expect_err("refused");
        assert!(matches!(
            err.code(),
            ErrorCode::TooLarge | ErrorCode::CorruptRecord
        ));
        assert!(load_read_only(store.dir()).expect("read").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_lock_file_is_refused() {
        let root = tempfile::tempdir().expect("tempdir");
        let (paths, store) = store_in(&root);
        let dir = paths.session_dir(&store.id());
        let lock_path = dir.join(LOCK_FILE);
        std::fs::remove_file(&lock_path).expect("remove");
        std::fs::write(dir.join("elsewhere"), "").expect("write");
        std::os::unix::fs::symlink(dir.join("elsewhere"), &lock_path).expect("symlink");
        let err = SessionStore::open_with_deadline(&dir, 0).expect_err("refused");
        assert_eq!(err.code(), ErrorCode::UnsafePath);
    }

    #[test]
    fn opening_a_torn_log_truncates_to_the_last_durable_boundary() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);
        store.append(user("durable")).expect("append");
        let path = store.events_path();
        let dir = store.dir().to_path_buf();
        let complete = std::fs::read(&path).expect("read");
        drop(store);

        // A crash mid-append leaves a fragment with no terminator.
        let mut torn = complete.clone();
        torn.extend_from_slice(b"{\"schema\":1,\"seq\":2,\"timestamp_m");
        std::fs::write(&path, &torn).expect("write");

        let reopened = SessionStore::open(&dir).expect("open");

        assert_eq!(reopened.next_seq(), EventSeq(2));
        assert_eq!(std::fs::read(&path).expect("read"), complete);
        assert_eq!(
            reopened.append(user("after the tear")).expect("append").seq,
            EventSeq(2)
        );
        let read = reopened.read().expect("read");
        assert_eq!(read.len(), 2);
        assert_eq!(read.truncated_at, None);
        assert_eq!(read.events[1].event, user("after the tear"));
    }

    #[cfg(unix)]
    #[test]
    fn a_widened_log_file_is_refused_on_open() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);
        store.append(user("x")).expect("append");
        let dir = store.dir().to_path_buf();
        let log_path = store.events_path();
        drop(store);

        std::fs::set_permissions(&log_path, std::fs::Permissions::from_mode(0o644)).expect("widen");
        let err = SessionStore::open(&dir).expect_err("refused");
        assert_eq!(err.code(), ErrorCode::UnsafePath);
    }

    #[test]
    fn a_reader_of_a_torn_log_is_not_disturbed_by_another_reader() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_paths, store) = store_in(&root);
        store.append(user("only")).expect("append");
        let dir = store.dir().to_path_buf();

        let mut handles = Vec::new();
        for _ in 0..8 {
            let dir = dir.clone();
            handles.push(std::thread::spawn(move || {
                load_read_only(&dir).expect("read").len()
            }));
        }
        for handle in handles {
            assert_eq!(handle.join().expect("join"), 1);
        }
    }
    #[test]
    fn usage_totals_saturate() {
        let mut total = UsageTotal {
            input_tokens: u64::MAX,
            output_tokens: 1,
        };
        total.record(10, 10);
        assert_eq!(total.input_tokens, u64::MAX);
        assert_eq!(total.output_tokens, 11);
        assert_eq!(total.total(), u64::MAX);
    }
}

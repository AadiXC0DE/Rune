//! The append-only session event log.
//!
//! One JSON object per line, schema version 1. The log is the authority for a
//! session: every other file in a session directory is derived from it and can
//! be rebuilt. Three properties are what make the format survive a crash:
//!
//! - Sequence numbers run contiguously from one, so a missing event is reported
//!   as a gap naming the missing index rather than read as a shorter
//!   conversation.
//! - A frame is written whole and fsynced, so a tear can only affect the last
//!   line of the file.
//! - A torn last line is dropped and reported, so the rest of the log stays
//!   readable and the caller can decide whether to truncate or to recover.

use camino::Utf8Path;
use rune_core::config::Effort;
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::id::EventSeq;
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Schema version written by this build.
pub const SCHEMA_VERSION: u32 = 1;

/// Largest accepted frame, in encoded bytes, excluding the line terminator.
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Largest accepted log file, in bytes, including every line terminator.
///
/// A session that reaches this size cannot be appended to; the caller is
/// expected to carry the transcript forward with a compaction event or to start
/// a new session.
pub const MAX_LOG_BYTES: u64 = 256 * 1024 * 1024;

/// Bytes of a corrupt frame kept in the error that reports it.
///
/// Bounded because the offending line can be as large as a frame, and an error
/// message is not a place to copy megabytes of input.
const EXCERPT_BYTES: usize = 64;

/// How much of the end of a log is read first to find its last frame, which is
/// a small one at the end of a turn.
const LAST_FRAME_WINDOW: u64 = 4 * 1024;

/// One recorded event.
///
/// Serialized with a `kind` tag, so a reader can dispatch on the variant
/// without knowing the position of any other field.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionEvent {
    /// A turn began.
    TurnStarted {
        /// Turn number, starting at one.
        turn: u64,
    },
    /// A running exchange saved its final outcome.
    TurnFinished {
        /// Turn whose outcome was saved.
        turn: u64,
    },
    /// The caller cancelled a turn, after any visible answer was recorded.
    TurnCancelled {
        /// Turn number of the cancelled exchange.
        turn: u64,
    },
    /// A turn failed, after any visible answer was recorded.
    TurnFailed {
        /// Turn number of the failed exchange.
        turn: u64,
        /// Stable failure code.
        code: ErrorCode,
        /// Human-readable failure cause.
        message: String,
    },
    /// The user contributed a message.
    UserMessage {
        /// Message text.
        text: String,
    },
    /// What the person wrote of the message before it, when that is not all of
    /// it: a command of the project, a file or a hook gave the rest.
    Typed {
        /// The person's own words.
        text: String,
    },
    /// The model contributed a message.
    AssistantMessage {
        /// Turn the message belongs to.
        turn: u64,
        /// Message text.
        text: String,
    },
    /// Complete assistant content accompanying the following display and tool records.
    AssistantContent {
        /// Serialized provider-neutral message, including native replay state.
        message: String,
    },
    /// Visible assistant text durably saved while a turn is still running.
    /// A final message or outcome supersedes these deltas during replay.
    AssistantDelta {
        /// Turn the delta belongs to.
        turn: u64,
        /// Additional visible text, without terminal control sequences.
        text: String,
    },
    /// Discards the text of a request attempt before retrying it.
    AssistantReset {
        /// Turn whose streamed text was cleared.
        turn: u64,
    },
    /// Replay boundary derived from a journal without a final outcome.
    /// This is synthesized by replay, rather than written by a dying process.
    TurnInterrupted {
        /// Turn that stopped before its outcome was saved.
        turn: u64,
    },
    /// The model asked for a tool call.
    ToolCall {
        /// Identifier assigned by the model.
        call_id: String,
        /// Tool name.
        name: String,
        /// Arguments as the model produced them.
        arguments: String,
    },
    /// A tool call sent in a near-miss form ran in a repaired form.
    ToolCallRepaired {
        /// Identifier of the call that was repaired.
        call_id: String,
        /// Tool name the model sent.
        from: String,
        /// Tool the call ran as.
        to: String,
        /// What was changed in the arguments, as short phrases.
        repairs: Vec<String>,
        /// The arguments the model saw from then on, under the name the call ran as.
        /// None when it saw the call as it had sent it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        arguments: Option<String>,
    },
    /// A tool call produced a result.
    ToolResult {
        /// Identifier of the call this answers.
        call_id: String,
        /// Whether the call succeeded.
        ok: bool,
        /// Result text, already bounded by the tool.
        output: String,
    },
    /// The transcript was compacted.
    Compaction {
        /// Last sequence number covered by the summary.
        through: u64,
        /// Summary that replaces the covered range.
        summary: String,
    },
    /// A harness note entered the conversation at history position `at`.
    HarnessNote {
        /// Turns the history held when the note entered it; for a note joined
        /// to a user turn, that turn's position minus one.
        at: u64,
        /// Where the note went.
        placement: NotePlacement,
        /// The note's text.
        text: String,
    },
    /// A checkpoint replaced the first `through` history turns; `message` is its full text.
    Checkpoint {
        /// Turns the history held when the checkpoint was installed.
        at: u64,
        /// Turns the checkpoint replaced.
        through: u64,
        /// The checkpoint turn's text.
        message: String,
    },
    /// A tool result's content was replaced in place (a receipt or a removed skill body).
    ResultReplaced {
        /// Turns the history held when the result was replaced.
        at: u64,
        /// Call whose result was replaced.
        call_id: String,
        /// The result's new content.
        content: String,
    },
    /// Requests ask for another effort from here on, noted at its place in the
    /// conversation so that every later request can repeat it there.
    EffortSet {
        /// Turns the history held at the request.
        at: u64,
        /// The effort noted, or none to take back the one of the last turn.
        effort: Option<Effort>,
    },
    /// A provider reported token usage.
    UsageRecorded {
        /// Input tokens.
        input_tokens: u64,
        /// Output tokens.
        output_tokens: u64,
    },
    /// The session title was set.
    TitleSet {
        /// Display title.
        title: String,
    },
    /// The user explicitly set the active session objective.
    ObjectiveSet {
        /// Objective text, retained independently of conversation compaction.
        objective: String,
    },
    /// The user explicitly replaced the objective with a positive token budget.
    ObjectiveBudgetSet {
        /// Exact objective text.
        objective: String,
        /// Maximum accounted input plus output tokens across provider attempts.
        token_budget: u64,
    },
    /// One provider attempt was charged to the active budgeted objective.
    ObjectiveTokensRecorded {
        /// Accounted input plus output tokens, including estimates when absent.
        tokens: u64,
    },
    /// The user explicitly pinned a constraint for subsequent provider requests.
    ConstraintPinned {
        /// Exact text, independent of conversation compaction.
        text: String,
    },
    /// The model settings and the mode for subsequent turns were saved.
    ModelSet(Choice),
    /// The session was created as a child of another.
    ///
    /// Recorded so the session can be kept out of ordinary discovery: a child is
    /// an implementation detail of its parent's turn, not a conversation the
    /// user started, and resuming one directly would run it without the parent's
    /// authority.
    ChildOf {
        /// Session that created this one.
        parent: String,
    },
    /// This independent session copied another session's inclusive prefix.
    ForkedFrom {
        /// Source session identifier.
        session: String,
        /// Last source event copied, using journal sequence positions.
        through: u64,
    },
    /// The workspace the session ran in was recorded.
    ///
    /// Written once, when the session is created, so a later listing can scope
    /// itself to a workspace without reading every session's contents.
    WorkspaceSet {
        /// Canonical workspace path.
        workspace: String,
    },
    /// The workspace was snapshotted at a turn boundary.
    WorkspaceCheckpoint {
        /// Turn the snapshot belongs to.
        turn: u64,
        /// `start` (before the turn changed anything) or `end`.
        boundary: Boundary,
        /// Git tree id in the shadow store.
        tree: String,
        /// Commit id that holds the tree.
        commit: String,
        /// Previous commit of this session, absent for the first.
        parent: Option<String>,
        /// Untracked files left out for size.
        skipped: Vec<String>,
        /// False when the snapshot did not finish before the turn changed files.
        complete: bool,
        /// The command it was taken before, for a snapshot in the middle of a
        /// turn; absent for one at the turn's start or end.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<String>,
        /// The files somebody else had changed during the turn, as far as is known:
        /// the one a tool was about to replace, for a snapshot taken because of
        /// that, or at the turn's end those that no call of it changed.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        outside: Vec<String>,
        /// Whether the turn had changed them before that, so that they hold both.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        mixed: bool,
        /// At the turn's end, the files it changed that the snapshot does not hold.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unheld: Vec<String>,
    },
    /// The workspace was put back to an earlier or later checkpoint.
    Restored {
        /// Turn the restore refers to: undone, redone, or restored to before.
        turn: u64,
        /// What asked for the restore.
        direction: RestoreDirection,
        /// Git tree or commit id the workspace was made to match.
        target: String,
        /// Commit of the snapshot taken just before restoring.
        saved: String,
        /// Commit of the files as the restore left them, where that is not
        /// `target`: what somebody else changed stays as it is.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        left: Option<String>,
    },
}

/// What a session runs with, as it was chosen last. It goes on with that.
#[derive(Clone, Default, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Choice {
    /// Selected model identifier.
    pub model: String,
    /// Selected reasoning effort; `auto` where none was selected.
    pub effort: Effort,
    /// The provider that serves the model, when the host has several.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// The permission mode. Absent in a log of an earlier version, and as text, so
    /// that one of a later version does not make the log unreadable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Whether the session is in plan mode, which only reads.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub planning: bool,
    /// The spending limit set in the session, in millionths of a dollar, and zero for
    /// none. Absent where the settings say it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_limit: Option<u64>,
}

/// What asked for a workspace restore.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestoreDirection {
    /// `/undo`: back to before the newest turn that changed files.
    Undo,
    /// `/redo`: forward to what the newest undo replaced.
    Redo,
    /// A restore to before a named turn.
    Turn,
}

/// Which side of a turn a workspace checkpoint was taken on.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Boundary {
    /// Before the turn changed anything.
    Start,
    /// After the turn's outcome was recorded.
    End,
}

/// Where a harness note entered the conversation.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotePlacement {
    /// Joined before the user turn at `at`: `{text}\n\n{prompt}`.
    PromptPrefix,
    /// Joined after the user turn at `at`: `{prompt}\n\n{text}`.
    PromptSuffix,
    /// Another text part of the user turn at `at`.
    UserPart,
    /// Its own user turn at position `at`.
    UserTurn,
    /// Its own assistant turn at position `at`.
    AssistantTurn,
}

impl SessionEvent {
    /// Returns the wire name of this event kind.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::TurnStarted { .. } => "turn_started",
            Self::TurnFinished { .. } => "turn_finished",
            Self::TurnCancelled { .. } => "turn_cancelled",
            Self::TurnFailed { .. } => "turn_failed",
            Self::UserMessage { .. } => "user_message",
            Self::Typed { .. } => "typed",
            Self::AssistantMessage { .. } => "assistant_message",
            Self::AssistantContent { .. } => "assistant_content",
            Self::AssistantDelta { .. } => "assistant_delta",
            Self::AssistantReset { .. } => "assistant_reset",
            Self::TurnInterrupted { .. } => "turn_interrupted",
            Self::ToolCall { .. } => "tool_call",
            Self::ToolCallRepaired { .. } => "tool_call_repaired",
            Self::ToolResult { .. } => "tool_result",
            Self::Compaction { .. } => "compaction",
            Self::HarnessNote { .. } => "harness_note",
            Self::Checkpoint { .. } => "checkpoint",
            Self::ResultReplaced { .. } => "result_replaced",
            Self::EffortSet { .. } => "effort_set",
            Self::UsageRecorded { .. } => "usage_recorded",
            Self::TitleSet { .. } => "title_set",
            Self::ObjectiveSet { .. } => "objective_set",
            Self::ObjectiveBudgetSet { .. } => "objective_budget_set",
            Self::ObjectiveTokensRecorded { .. } => "objective_tokens_recorded",
            Self::ConstraintPinned { .. } => "constraint_pinned",
            Self::ModelSet(_) => "model_set",
            Self::WorkspaceSet { .. } => "workspace_set",
            Self::WorkspaceCheckpoint { .. } => "workspace_checkpoint",
            Self::Restored { .. } => "restored",
            Self::ChildOf { .. } => "child_of",
            Self::ForkedFrom { .. } => "forked_from",
        }
    }
}

/// One line of the log.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct EventFrame {
    /// Schema version of the frame.
    pub schema: u32,
    /// Position in the log, contiguous from one.
    pub seq: EventSeq,
    /// Milliseconds since the Unix epoch, increasing within one log.
    pub timestamp_ms: u64,
    /// The event body.
    pub event: SessionEvent,
}

impl EventFrame {
    /// Builds a frame at the current schema version.
    #[must_use]
    pub fn new(seq: EventSeq, timestamp_ms: u64, event: SessionEvent) -> Self {
        Self {
            schema: SCHEMA_VERSION,
            seq,
            timestamp_ms,
            event,
        }
    }

    /// Encodes the frame as one line, without its terminator.
    ///
    /// The result never contains a newline: serialization escapes control
    /// characters, so a payload holding one cannot split the frame across two
    /// lines.
    pub fn encode(&self) -> Result<String> {
        self.encode_with_limit(MAX_FRAME_BYTES)
    }

    /// Encodes the frame, rejecting one larger than `limit` bytes.
    ///
    /// The limit is a parameter so the bound can be exercised at its exact
    /// boundary without building a frame of the production size.
    pub fn encode_with_limit(&self, limit: usize) -> Result<String> {
        self.check()?;
        let line = serde_json::to_string(self)?;
        if line.len() > limit {
            return Err(
                RuneError::too_large("event_frame", line.len(), limit).with_invariant("frame_size")
            );
        }
        Ok(line)
    }

    /// Decodes one line into a frame.
    ///
    /// The error names the sequence number when the line still carries one, and
    /// always names the violated invariant.
    pub fn decode(line: &str) -> Result<Self> {
        let frame: Self =
            serde_json::from_str(line).map_err(|cause| encoding_error(line, &cause))?;
        frame.check()?;
        Ok(frame)
    }

    /// Rejects a frame that must never reach the log.
    fn check(&self) -> Result<()> {
        if self.schema != SCHEMA_VERSION {
            return Err(RuneError::new(
                ErrorCode::UnsupportedVersion,
                format!(
                    "event {} uses schema version {}, this build reads {SCHEMA_VERSION}",
                    self.seq, self.schema
                ),
            )
            .with_invariant("schema_version")
            .with_observed(format!("schema {}", self.schema))
            .with_hint("upgrade Rune to read this session, or recover it into a new one"));
        }
        if self.seq.0 == 0 {
            return Err(RuneError::invariant(
                "event_sequence",
                "event sequence starts at 1, found 0",
            )
            .with_observed("seq 0"));
        }
        Ok(())
    }
}

/// Returns milliseconds since the Unix epoch.
///
/// A clock reading before the epoch is reported as zero rather than as a
/// negative value, which the frame schema has no room for.
pub(crate) fn now_millis() -> u64 {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

/// Why a log stopped being readable.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum LogStop {
    /// The file ends inside a frame, so the fragment was dropped.
    TornTail,
    /// A frame was rejected; the error names the sequence and the invariant.
    Rejected(RuneError),
}

/// A log read that keeps whatever was still valid.
///
/// Used by recovery, which must report what it salvaged rather than refuse the
/// whole file.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct LogSalvage {
    /// Frames read before the first defect, contiguous from sequence one.
    pub events: Vec<EventFrame>,
    /// What stopped the read, when anything did.
    pub stop: Option<LogStop>,
    /// Byte offset where salvaging stopped.
    pub stop_offset: Option<u64>,
    /// Frames left unread, counting the one that was rejected.
    pub dropped_frames: u64,
    /// Bytes left unread.
    pub dropped_bytes: u64,
}

impl LogSalvage {
    /// Returns true when the file ended inside a frame.
    #[must_use]
    pub fn is_torn(&self) -> bool {
        matches!(self.stop, Some(LogStop::TornTail))
    }

    /// Returns the error that stopped the read, when a frame was rejected.
    #[must_use]
    pub fn defect(&self) -> Option<&RuneError> {
        match &self.stop {
            Some(LogStop::Rejected(err)) => Some(err),
            _ => None,
        }
    }

    /// Returns the number of salvaged frames.
    #[must_use]
    pub fn salvaged(&self) -> u64 {
        frame_count(self.events.len())
    }

    /// Converts the salvage into a read, rejecting a defect that is not a tear.
    ///
    /// A torn tail is reported rather than failed, because it is the expected
    /// state after a crash. Any other defect means the log contradicts itself
    /// and must not be read as a shorter conversation.
    pub fn into_read(self) -> Result<LogRead> {
        match self.stop {
            Some(LogStop::Rejected(err)) => Err(err),
            _ => Ok(LogRead {
                events: self.events,
                truncated_at: self.stop_offset,
            }),
        }
    }
}

/// The readable prefix of a log, plus where reading stopped.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct LogRead {
    /// Frames read, contiguous from sequence one.
    pub events: Vec<EventFrame>,
    /// Byte offset of the first byte dropped because the log ended mid-frame.
    pub truncated_at: Option<u64>,
}

impl LogRead {
    /// Returns true when a partial frame was dropped.
    #[must_use]
    pub const fn is_truncated(&self) -> bool {
        self.truncated_at.is_some()
    }

    /// Returns true when no event was read.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Returns the number of events read.
    #[must_use]
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// Returns the last sequence number read.
    #[must_use]
    pub fn last_seq(&self) -> Option<EventSeq> {
        self.events.last().map(|frame| frame.seq)
    }
}

#[cfg(debug_assertions)]
std::thread_local! {
    static LOGS_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many logs this thread has read whole, in a debug build. Reading one more
/// often than needed is seen by nobody until the log is large, so tests count.
#[cfg(debug_assertions)]
#[must_use]
pub fn logs_read() -> usize {
    LOGS_READ.with(std::cell::Cell::get)
}

/// Most threads that look at sessions at once.
const READERS: usize = 8;

/// Bytes from which a log is large. Only one large log is in memory at a time,
/// however many threads read, so looking at many costs no more than the largest one
/// and a few small ones.
const LARGE_LOG: u64 = 8 * 1024 * 1024;

/// Held while a large log is in memory.
static LARGE: Mutex<()> = Mutex::new(());

/// Waits until no other large log is read, if this is one.
fn in_turn(path: &Utf8Path) -> Option<MutexGuard<'static, ()>> {
    let size = std::fs::metadata(path).map_or(0, |log| log.len());
    (size >= LARGE_LOG).then(|| LARGE.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Does something with each of many sessions on a few threads, and returns what
/// came of it in their order. Opening their files is what takes the time.
pub fn for_each_session<T: Send>(
    dirs: &[camino::Utf8PathBuf],
    each: impl Fn(&Utf8Path) -> T + Sync,
) -> Vec<T> {
    let done: Vec<Mutex<Option<T>>> = dirs.iter().map(|_| Mutex::new(None)).collect();
    on_threads(dirs.len(), &|at| {
        if let (Some(dir), Some(slot)) = (dirs.get(at), done.get(at)) {
            let out = each(dir);
            *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(out);
        }
    });
    done.into_iter()
        .filter_map(|slot| slot.into_inner().unwrap_or_else(PoisonError::into_inner))
        .collect()
}

/// Calls `each` with every number below `count`, on a few threads.
fn on_threads(count: usize, each: &(dyn Fn(usize) + Sync)) {
    let threads = std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(READERS)
        .min(count);
    if threads <= 1 {
        (0..count).for_each(each);
        return;
    }
    let next = AtomicUsize::new(0);
    #[cfg(debug_assertions)]
    let read = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let at = next.fetch_add(1, Ordering::Relaxed);
                    if at >= count {
                        break;
                    }
                    each(at);
                }
                #[cfg(debug_assertions)]
                read.fetch_add(logs_read(), Ordering::Relaxed);
            });
        }
    });
    // What these threads read counts for the one that asked.
    #[cfg(debug_assertions)]
    LOGS_READ.with(|count| count.set(count.get().saturating_add(read.into_inner())));
}

/// Reads a log, rejecting a defect that is not a torn tail.
///
/// A missing file reads as an empty log. A file with a gap, a rejected frame,
/// or an oversize frame fails with a typed error naming the sequence and the
/// invariant.
pub fn read_log(path: &Utf8Path) -> Result<LogRead> {
    read_log_limited(path, MAX_LOG_BYTES)
}

/// Hands each frame of a log to `each`, and tells where the last whole one ends
/// and whether something follows it. Fails as [`read_log`] does.
pub(crate) fn follow_log(path: &Utf8Path, each: &mut dyn FnMut(EventFrame)) -> Result<(u64, bool)> {
    let _turn = in_turn(path);
    let bytes = read_log_bytes(path, MAX_LOG_BYTES)?.unwrap_or_default();
    let torn = salvage_from(&bytes, EventSeq::FIRST, each)
        .into_read()?
        .truncated_at;
    Ok((torn.unwrap_or(bytes.len() as u64), torn.is_some()))
}

/// Hands the frames that begin `from` bytes into a log to `each`, of which `first`
/// is the next in order, and tells where the last whole one ends. `None` when no
/// frame ends at `from`, or what follows does not go on from there.
pub(crate) fn follow_on(
    path: &Utf8Path,
    from: u64,
    first: EventSeq,
    each: &mut dyn FnMut(EventFrame),
) -> Option<u64> {
    let mut file = std::fs::File::open(path).ok()?;
    file.seek(SeekFrom::Start(from.checked_sub(1)?)).ok()?;
    let bytes = read_log_bytes_capped(file, MAX_LOG_BYTES).ok()?;
    let salvage = salvage_from(bytes.strip_prefix(b"\n")?, first, each);
    if salvage.defect().is_some() {
        return None;
    }
    let whole = (bytes.len() as u64).saturating_sub(1);
    Some(from.saturating_add(salvage.stop_offset.unwrap_or(whole)))
}

/// Hands every message of the user and the model to `each`, in log order, until it
/// returns false.
///
/// The results of tools are most of a log. Their lines are told by how they begin
/// and not decoded, which is where the time of reading a log goes.
pub fn read_messages(path: &Utf8Path, mut each: impl FnMut(EventFrame) -> bool) -> Result<()> {
    let _turn = in_turn(path);
    let bytes = read_log_bytes(path, MAX_LOG_BYTES)?.unwrap_or_default();
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        // What does not end was cut short.
        let Some(line) = line.strip_suffix(b"\n") else {
            break;
        };
        if is_message(line) && !each(decode_line(line)?) {
            break;
        }
    }
    Ok(())
}

/// Whether a line of a log can be a message. One that does not begin as frames
/// are written here is taken for one.
fn is_message(line: &[u8]) -> bool {
    const KIND: &[u8] = b"\"event\":{\"kind\":\"";
    /// Longest beginning: the version and two numbers of twenty digits.
    const BEFORE: usize = 96;
    let head = line.get(..BEFORE.min(line.len())).unwrap_or(line);
    let kind = head.windows(KIND.len()).position(|part| part == KIND);
    let Some(kind) = kind.and_then(|at| line.get(at.saturating_add(KIND.len())..)) else {
        return true;
    };
    kind.starts_with(b"user_message\"") || kind.starts_with(b"assistant_message\"")
}

/// What a log says its session was left on; nothing for one of an earlier version.
/// Only the lines that say it are read as events.
pub fn last_choice(path: &Utf8Path) -> Option<Choice> {
    let bytes = read_log_bytes(path, MAX_LOG_BYTES).ok()??;
    let says = |line: &&[u8]| {
        // A frame names its kind first of all that is in the event.
        let head = line.get(..200).unwrap_or(line);
        String::from_utf8_lossy(head).contains(r#""kind":"model_set""#)
    };
    bytes
        .rsplit(|byte| *byte == b'\n')
        .filter(says)
        .find_map(|line| match decode_line(line).ok()?.event {
            SessionEvent::ModelSet(choice) => Some(choice),
            _ => None,
        })
}

/// Tells when the last whole frame of a log was written, in milliseconds since
/// the epoch, from the end of the file alone.
///
/// This is what orders sessions, and reading each of them whole to learn it
/// takes longer the more there are. `None` when the end holds no frame.
#[must_use]
pub fn last_written(path: &Utf8Path) -> Option<u64> {
    let mut file = std::fs::File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    let mut window = LAST_FRAME_WINDOW;
    loop {
        let start = size.saturating_sub(window);
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut bytes = vec![0; usize::try_from(size.saturating_sub(start)).ok()?];
        file.read_exact(&mut bytes).ok()?;
        // What follows the last line end is a frame cut short; the line before
        // the first one may have begun before the window.
        let mut lines = bytes.rsplit(|byte| *byte == b'\n').skip(1).peekable();
        while let Some(line) = lines.next() {
            if (start == 0 || lines.peek().is_some())
                && let Ok(frame) = decode_line(line)
            {
                return Some(frame.timestamp_ms);
            }
        }
        if start == 0 {
            return None;
        }
        window = window.saturating_mul(8);
    }
}

/// Reads a log with an explicit file size bound, even if it grows during reading.
pub fn read_log_limited(path: &Utf8Path, limit: u64) -> Result<LogRead> {
    let bytes = read_log_bytes(path, limit)?.unwrap_or_default();
    salvage_bytes(&bytes).into_read()
}

/// Reads a log, keeping the longest valid prefix instead of failing.
///
/// Only input and output failures are returned. A damaged log is reported
/// through [`LogSalvage::stop`].
pub fn salvage_log(path: &Utf8Path) -> Result<LogSalvage> {
    salvage_log_limited(path, MAX_LOG_BYTES)
}

/// Reads a log with an explicit file size bound, keeping the valid prefix.
/// Growth past the bound is a size error rather than a salvaged or torn prefix.
pub fn salvage_log_limited(path: &Utf8Path, limit: u64) -> Result<LogSalvage> {
    let bytes = read_log_bytes(path, limit)?.unwrap_or_default();
    Ok(salvage_bytes(&bytes))
}

/// The frames of a damaged log that can be read, each with the bytes of its line. What
/// follows a line that cannot is among them, as far as it goes on from there.
pub(crate) fn readable(path: &Utf8Path) -> Result<Vec<(EventFrame, u64)>> {
    let bytes = read_log_bytes(path, MAX_LOG_BYTES)?.unwrap_or_default();
    let mut frames: Vec<(EventFrame, u64)> = Vec::new();
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        if let Some(text) = line.strip_suffix(b"\n")
            && text.len() <= MAX_FRAME_BYTES
            && let Ok(frame) = decode_line(text)
            && frames.last().is_none_or(|(last, _)| last.seq < frame.seq)
        {
            frames.push((frame, line.len() as u64));
        }
    }
    Ok(frames)
}

/// Rejects an append that would push the log past [`MAX_LOG_BYTES`].
///
/// `current` is the size of the file and `additional` the encoded size of the
/// line about to be written, terminator included.
pub fn check_log_capacity(current: u64, additional: usize) -> Result<()> {
    let additional = u64::try_from(additional).unwrap_or(u64::MAX);
    let total = current.saturating_add(additional);
    if total > MAX_LOG_BYTES {
        return Err(size_error("event_log", total, MAX_LOG_BYTES).with_invariant("log_size"));
    }
    Ok(())
}

/// Reads a log file as bytes after verifying it is a private regular file.
///
/// The file is read as bytes rather than through `rune_core::paths::read_private`
/// because a tear can land inside a multi-byte character, and a lossy decode of
/// the torn tail keeps the frames before it reachable.
fn read_log_bytes(path: &Utf8Path, limit: u64) -> Result<Option<Vec<u8>>> {
    if log_file(path, limit)?.is_none() {
        return Ok(None);
    }
    let file = std::fs::File::open(path)?;
    #[cfg(debug_assertions)]
    LOGS_READ.with(|count| count.set(count.get().saturating_add(1)));
    Ok(Some(read_log_bytes_capped(file, limit)?))
}

/// Looks at a log file and verifies that it may be read. None when there is none.
pub(crate) fn log_file(path: &Utf8Path, limit: u64) -> Result<Option<std::fs::Metadata>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    check_private(path, &meta)?;
    if meta.len() > limit {
        return Err(size_error("event_log", meta.len(), limit).with_invariant("log_size"));
    }
    Ok(Some(meta))
}

/// Reads at most the limit plus one byte, so growth cannot bypass the size bound.
fn read_log_bytes_capped(reader: impl Read, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    // The extra byte distinguishes an exact fit from an oversized log without
    // accepting the bounded prefix as a complete log or a torn tail.
    reader
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)?;
    let observed = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if observed > limit {
        return Err(size_error("event_log", observed, limit).with_invariant("log_size"));
    }
    Ok(bytes)
}

/// Verifies that a path is a regular private file with a single link.
///
/// Mirrors the write path checks in `rune_core::paths`, which cannot be reused
/// here because they only run alongside a read into a `String`.
fn check_private(path: &Utf8Path, meta: &std::fs::Metadata) -> Result<()> {
    if meta.file_type().is_symlink() {
        return Err(RuneError::new(
            ErrorCode::UnsafePath,
            format!("`{path}` is a symbolic link"),
        )
        .with_hint("session files must be real files"));
    }
    if !meta.is_file() {
        return Err(RuneError::new(
            ErrorCode::UnsafePath,
            format!("`{path}` exists and is not a regular file"),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        let mode = meta.mode() & 0o777;
        if mode & !rune_core::paths::FILE_MODE != 0 {
            return Err(RuneError::new(
                ErrorCode::UnsafePath,
                format!(
                    "`{path}` has mode {mode:o}, expected {:o} or narrower",
                    rune_core::paths::FILE_MODE
                ),
            )
            .with_hint(format!(
                "run `chmod {:o} {path}`",
                rune_core::paths::FILE_MODE
            )));
        }
        if meta.nlink() != 1 {
            return Err(RuneError::new(
                ErrorCode::UnsafePath,
                format!("`{path}` has {} hard links", meta.nlink()),
            )
            .with_hint("Rune refuses session files with multiple links"));
        }
    }
    Ok(())
}

/// Parses a whole log body, keeping the longest valid prefix.
fn salvage_bytes(bytes: &[u8]) -> LogSalvage {
    let mut events = Vec::new();
    let salvage = salvage_from(bytes, EventSeq::FIRST, &mut |frame| events.push(frame));
    LogSalvage { events, ..salvage }
}

/// Parses a part of a log that begins with the frame `expected`, as
/// [`salvage_bytes`] does, but hands the frames to `each`.
fn salvage_from(
    bytes: &[u8],
    mut expected: EventSeq,
    each: &mut dyn FnMut(EventFrame),
) -> LogSalvage {
    let mut cursor = 0_usize;
    let mut stop: Option<(LogStop, usize)> = None;

    while cursor < bytes.len() {
        let rest = &bytes[cursor..];
        let start = cursor;
        let (line, terminated) = match rest.iter().position(|byte| *byte == b'\n') {
            Some(index) => (rest.split_at(index).0, true),
            None => (rest, false),
        };
        cursor = start
            .saturating_add(line.len())
            .saturating_add(usize::from(terminated));

        if line.len() > MAX_FRAME_BYTES {
            let err = size_error(
                "event_frame",
                u64::try_from(line.len()).unwrap_or(u64::MAX),
                u64::try_from(MAX_FRAME_BYTES).unwrap_or(u64::MAX),
            )
            .with_invariant("frame_size");
            stop = Some((LogStop::Rejected(err), start));
            break;
        }

        // A frame without its terminator is never accepted, whatever it
        // decodes to. Accepting one would let the next append land on the same
        // line as this frame, turning two events into one unreadable line.
        if !terminated {
            stop = Some((LogStop::TornTail, start));
            break;
        }

        match decode_line(line) {
            Ok(frame) if frame.seq == expected => {
                expected = frame.seq.next();
                each(frame);
            }
            Ok(frame) => {
                stop = Some((LogStop::Rejected(sequence_gap(expected, frame.seq)), start));
                break;
            }
            Err(err) => {
                stop = Some((LogStop::Rejected(err), start));
                break;
            }
        }
    }

    let stop_offset = stop
        .as_ref()
        .map(|(_, offset)| u64::try_from(*offset).unwrap_or(u64::MAX));

    let (stop_kind, dropped_bytes, dropped_frames) = match stop {
        Some((kind, offset)) => {
            let dropped = &bytes[offset..];
            (
                Some(kind),
                u64::try_from(dropped.len()).unwrap_or(u64::MAX),
                count_frames(dropped),
            )
        }
        None => (None, 0, 0),
    };

    LogSalvage {
        events: Vec::new(),
        stop_offset,
        stop: stop_kind,
        dropped_bytes,
        dropped_frames,
    }
}

/// Decodes one raw line, reporting invalid UTF-8 as corruption.
fn decode_line(line: &[u8]) -> Result<EventFrame> {
    let text = std::str::from_utf8(line).map_err(|err| {
        let at = err.valid_up_to();
        RuneError::invariant(
            "frame_encoding",
            format!("an event frame is not valid UTF-8 at its byte {at}"),
        )
        .with_observed(format!("byte {at}"))
    })?;
    EventFrame::decode(text)
}

/// Builds the error reported for a line that is not a frame.
fn encoding_error(line: &str, cause: &serde_json::Error) -> RuneError {
    let observed = observed_seq(line);
    match observed {
        Some(seq) => RuneError::invariant(
            "frame_encoding",
            format!("event {seq} is not a valid event frame: {cause}"),
        )
        .with_observed(format!("seq {seq}")),
        None => RuneError::invariant(
            "frame_encoding",
            format!("an event frame is not valid JSON: {cause}"),
        )
        .with_observed(excerpt(line)),
    }
}

/// Builds the error reported for a sequence number out of order.
fn sequence_gap(expected: EventSeq, found: EventSeq) -> RuneError {
    RuneError::invariant(
        "event_sequence",
        format!("session log is missing event {expected}, found event {found}"),
    )
    .with_observed(format!("seq {found}"))
    .with_hint("recover the session to keep the events before the gap")
}

/// Builds the error reported for a size bound.
fn size_error(field: &str, observed: u64, limit: u64) -> RuneError {
    RuneError::too_large(
        field,
        usize::try_from(observed).unwrap_or(usize::MAX),
        usize::try_from(limit).unwrap_or(usize::MAX),
    )
}

/// Returns the sequence number still visible in a corrupt line.
///
/// Best effort: the value is only used to make the error easier to act on.
fn observed_seq(line: &str) -> Option<u64> {
    let rest = line.strip_prefix("{\"schema\"")?;
    let rest = rest.split_once("\"seq\":")?.1;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// Returns a bounded, printable excerpt of a corrupt line.
fn excerpt(line: &str) -> String {
    let truncated = line.len() > EXCERPT_BYTES;
    let mut text: String = line
        .chars()
        .take(EXCERPT_BYTES)
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    if truncated {
        text.push_str("...");
    }
    text
}

/// Counts the frames a byte range holds.
fn count_frames(region: &[u8]) -> u64 {
    let mut count = 0_usize;
    for byte in region {
        if *byte == b'\n' {
            count = count.saturating_add(1);
        }
    }
    let partial = usize::from(region.last().is_some_and(|byte| *byte != b'\n'));
    frame_count(count.saturating_add(partial))
}

/// Converts a length to the type used in reports.
fn frame_count(len: usize) -> u64 {
    u64::try_from(len).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use camino::Utf8PathBuf;
    use rune_core::error::ErrorCode;
    use rune_core::paths::write_private;
    use std::str::FromStr;

    fn frame(seq: u64, event: SessionEvent) -> EventFrame {
        EventFrame::new(EventSeq(seq), 1_000_u64.saturating_add(seq), event)
    }

    fn message(seq: u64) -> EventFrame {
        frame(
            seq,
            SessionEvent::UserMessage {
                text: format!("message {seq}"),
            },
        )
    }

    fn body(frames: &[EventFrame]) -> String {
        let mut text = String::new();
        for frame in frames {
            text.push_str(&frame.encode().expect("encode"));
            text.push('\n');
        }
        text
    }

    fn log_path(dir: &tempfile::TempDir) -> Utf8PathBuf {
        Utf8PathBuf::from_path_buf(dir.path().join("events.jsonl")).expect("utf8 path")
    }

    fn write_log(path: &Utf8Path, contents: &str) {
        write_private(path, contents).expect("write log");
    }

    #[test]
    fn every_event_kind_round_trips() {
        let events = [
            SessionEvent::TurnStarted { turn: 1 },
            SessionEvent::TurnFailed {
                turn: 1,
                code: ErrorCode::IncompleteStream,
                message: "the response stream ended without a completion event".to_owned(),
            },
            SessionEvent::UserMessage {
                text: "line one\nline two".to_owned(),
            },
            SessionEvent::AssistantMessage {
                turn: 1,
                text: "answer".to_owned(),
            },
            SessionEvent::ToolCall {
                call_id: "call_1".to_owned(),
                name: "read_file".to_owned(),
                arguments: "{\"path\":\"a.rs\"}".to_owned(),
            },
            SessionEvent::ToolCallRepaired {
                call_id: "call_1".to_owned(),
                from: "cat".to_owned(),
                to: "read_file".to_owned(),
                repairs: vec!["`line_count` was a string".to_owned()],
                arguments: Some("{\"path\":\"a.rs\"}".to_owned()),
            },
            SessionEvent::ToolResult {
                call_id: "call_1".to_owned(),
                ok: true,
                output: "contents".to_owned(),
            },
            SessionEvent::Compaction {
                through: 4,
                summary: "summary".to_owned(),
            },
            SessionEvent::HarnessNote {
                at: 2,
                placement: NotePlacement::PromptPrefix,
                text: "note".to_owned(),
            },
            SessionEvent::Checkpoint {
                at: 6,
                through: 4,
                message: "<conversation-checkpoint>".to_owned(),
            },
            SessionEvent::ResultReplaced {
                at: 6,
                call_id: "call_1".to_owned(),
                content: "receipt".to_owned(),
            },
            SessionEvent::EffortSet {
                at: 6,
                effort: Some(Effort::Low),
            },
            SessionEvent::UsageRecorded {
                input_tokens: 10,
                output_tokens: 3,
            },
            SessionEvent::TitleSet {
                title: "tidy the parser".to_owned(),
            },
            SessionEvent::ModelSet(Choice {
                model: "fixture/model".to_owned(),
                effort: Effort::Max,
                provider: Some("fixture".to_owned()),
                mode: None,
                planning: false,
                spend_limit: None,
            }),
        ];

        for (index, event) in events.iter().enumerate() {
            let seq = u64::try_from(index).expect("index") + 1;
            let original = frame(seq, event.clone());
            let line = original.encode().expect("encode");
            let decoded = EventFrame::decode(&line).expect("decode");
            assert_eq!(decoded, original);
        }
    }

    #[test]
    fn checkpoint_event_round_trips() {
        let original = frame(
            3,
            SessionEvent::WorkspaceCheckpoint {
                turn: 2,
                boundary: Boundary::End,
                tree: "4b825dc642cb6eb9a060e54bf8d69288fbee4904".to_owned(),
                commit: "c0ffee".to_owned(),
                parent: Some("beef".to_owned()),
                skipped: vec!["big.bin".to_owned()],
                complete: false,
                before: None,
                outside: Vec::new(),
                mixed: false,
                unheld: Vec::new(),
            },
        );
        let line = original.encode().expect("encode");
        let value: serde_json::Value = serde_json::from_str(&line).expect("json");
        // As every version before the field wrote it.
        assert_eq!(value["event"].get("before"), None);
        assert_eq!(value["event"].get("outside"), None);
        assert_eq!(value["event"].get("unheld"), None);
        assert_eq!(value["event"]["kind"], "workspace_checkpoint");
        assert_eq!(value["event"]["boundary"], "end");
        assert_eq!(original.event.kind(), "workspace_checkpoint");
        assert_eq!(EventFrame::decode(&line).expect("decode"), original);
    }

    #[test]
    fn an_encoded_frame_is_one_line() {
        let original = frame(
            1,
            SessionEvent::UserMessage {
                text: "first\nsecond\r\nthird".to_owned(),
            },
        );
        let line = original.encode().expect("encode");
        assert!(!line.contains('\n'), "frame carried a newline: {line}");
        assert!(!line.contains('\r'));
    }

    #[test]
    fn an_unknown_schema_version_is_reported() {
        let line =
            r#"{"schema":9,"seq":1,"timestamp_ms":5,"event":{"kind":"turn_started","turn":1}}"#;
        let err = EventFrame::decode(line).expect_err("rejected");
        assert_eq!(err.code(), ErrorCode::UnsupportedVersion);
        assert_eq!(err.detail().invariant.as_deref(), Some("schema_version"));
        assert!(err.detail().hint.is_some());
    }

    #[test]
    fn a_zero_sequence_is_rejected_by_name() {
        let line =
            r#"{"schema":1,"seq":0,"timestamp_ms":5,"event":{"kind":"turn_started","turn":1}}"#;
        let err = EventFrame::decode(line).expect_err("rejected");
        assert_eq!(err.code(), ErrorCode::CorruptRecord);
        assert_eq!(err.detail().invariant.as_deref(), Some("event_sequence"));
        assert!(err.message().contains("sequence"));
    }

    #[test]
    fn a_truncated_frame_names_its_sequence_number() {
        let line = r#"{"schema":1,"seq":7,"timestamp_ms":5,"event":{"kind":"user_"#;
        let err = EventFrame::decode(line).expect_err("rejected");
        assert_eq!(err.code(), ErrorCode::CorruptRecord);
        assert_eq!(err.detail().invariant.as_deref(), Some("frame_encoding"));
        assert_eq!(err.detail().observed.as_deref(), Some("seq 7"));
        assert!(err.message().contains("event 7"));
    }

    #[test]
    fn a_corrupt_line_is_excerpted_not_echoed_whole() {
        let line = format!("not json at all {}", "x".repeat(4096));
        let err = EventFrame::decode(&line).expect_err("rejected");
        let observed = err.detail().observed.clone().expect("observed");
        assert!(observed.len() < 96, "excerpt was {} bytes", observed.len());
        assert!(observed.ends_with("..."));
    }

    #[test]
    fn a_frame_encodes_and_decodes_at_the_boundary() {
        let original = message(1);
        let limit = original.encode().expect("encode").len();

        let exact = message(1).encode_with_limit(limit).expect("at the limit");
        assert_eq!(exact.len(), limit);
        assert_eq!(EventFrame::decode(&exact).expect("decode"), original);

        let err = message(1)
            .encode_with_limit(limit.saturating_sub(1))
            .expect_err("over the limit");
        assert_eq!(err.code(), ErrorCode::TooLarge);
        assert_eq!(err.detail().invariant.as_deref(), Some("frame_size"));
    }

    #[test]
    fn a_frame_exactly_at_the_production_cap_is_accepted() {
        let base = frame(
            1,
            SessionEvent::UserMessage {
                text: String::new(),
            },
        );
        let empty = base.encode().expect("encode").len();
        let text = "a".repeat(MAX_FRAME_BYTES.saturating_sub(empty));
        let full = frame(1, SessionEvent::UserMessage { text });
        let line = full.encode().expect("at the cap");
        assert_eq!(line.len(), MAX_FRAME_BYTES);
        assert_eq!(EventFrame::decode(&line).expect("decode"), full);
    }

    #[test]
    fn a_frame_one_byte_past_the_production_cap_is_rejected() {
        let base = frame(
            1,
            SessionEvent::UserMessage {
                text: String::new(),
            },
        );
        let empty = base.encode().expect("encode").len();
        let text = "a".repeat(MAX_FRAME_BYTES.saturating_sub(empty).saturating_add(1));
        let err = frame(1, SessionEvent::UserMessage { text })
            .encode()
            .expect_err("over the cap");
        assert_eq!(err.code(), ErrorCode::TooLarge);
        assert_eq!(err.detail().observed.as_deref(), Some("67108865"));
    }

    #[test]
    fn a_contiguous_log_reads_completely() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = log_path(&dir);
        let frames = vec![message(1), message(2), message(3)];
        write_log(&path, &body(&frames));

        let read = read_log(&path).expect("read");
        assert_eq!(read.events, frames);
        assert_eq!(read.last_seq(), Some(EventSeq(3)));
        assert!(!read.is_truncated());
        assert_eq!(read.len(), 3);
    }

    #[test]
    fn a_gap_names_the_missing_index() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = log_path(&dir);
        write_log(&path, &body(&[message(1), message(2), message(4)]));

        let err = read_log(&path).expect_err("rejected");
        assert_eq!(err.code(), ErrorCode::CorruptRecord);
        assert_eq!(err.detail().invariant.as_deref(), Some("event_sequence"));
        assert!(
            err.message().contains("missing event 3"),
            "message was `{}`",
            err.message()
        );
    }

    #[test]
    fn a_duplicate_sequence_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = log_path(&dir);
        write_log(&path, &body(&[message(1), message(2), message(2)]));

        let err = read_log(&path).expect_err("rejected");
        assert!(err.message().contains("missing event 3"));
    }

    #[test]
    fn a_log_that_does_not_start_at_one_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = log_path(&dir);
        write_log(&path, &body(&[message(2)]));

        let err = read_log(&path).expect_err("rejected");
        assert!(err.message().contains("missing event 1"));
    }

    #[test]
    fn large_logs_are_in_memory_one_at_a_time() {
        let root = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(root.path()).expect("utf8");
        let text = "x".repeat(usize::try_from(LARGE_LOG).expect("size"));
        let event = SessionEvent::UserMessage { text };
        let line = EventFrame::new(EventSeq(1), 1, event)
            .encode()
            .expect("line");
        let logs: Vec<_> = (0..4).map(|n| root.join(format!("{n}.jsonl"))).collect();
        for log in &logs {
            write_private(log, &format!("{line}\n")).expect("log");
        }
        let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let read = for_each_session(&logs, |log| {
            read_messages(log, |_| {
                most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(30));
                now.fetch_sub(1, Ordering::SeqCst);
                true
            })
            .is_ok()
        });
        assert_eq!(read, [true; 4]);
        assert_eq!(most.into_inner(), 1);
    }

    #[test]
    fn messages_are_found_whatever_a_line_looks_like() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = log_path(&dir);
        let tool = frame(
            2,
            SessionEvent::ToolResult {
                call_id: "c".to_owned(),
                ok: true,
                output: "\"event\":{\"kind\":\"user_message\"".to_owned(),
            },
        );
        // Written by hand: other spaces, another order.
        let own = "{\"event\": {\"text\": \"by hand\", \"kind\": \"user_message\"}, \"timestamp_ms\": 5, \"seq\": 3, \"schema\": 1}\n";
        let mut far = message(4);
        far.seq = EventSeq(u64::MAX);
        far.timestamp_ms = u64::MAX;
        let torn = body(&[message(5)]);
        let log = [
            body(&[message(1), tool]).as_str(),
            own,
            body(&[far]).as_str(),
            torn.trim_end(),
        ]
        .concat();
        write_log(&path, &log);
        let mut found = Vec::new();
        read_messages(&path, |frame| {
            if let SessionEvent::UserMessage { text } = frame.event {
                found.push(text);
            }
            true
        })
        .expect("read");
        assert_eq!(found, ["message 1", "by hand", "message 4"]);
        assert!(!is_message(
            body(&[message(1)]).replace("user", "tool").as_bytes()
        ));
    }

    #[test]
    fn a_torn_final_frame_reads_to_the_last_complete_event() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = log_path(&dir);
        let frames = vec![message(1), message(2), message(3)];
        let complete = body(&frames);
        let torn = format!("{complete}{}", message(4).encode().expect("encode"));
        let torn = &torn[..torn.len().saturating_sub(5)];
        write_log(&path, torn);

        let read = read_log(&path).expect("read");
        assert_eq!(read.events, frames);
        assert_eq!(
            read.truncated_at,
            Some(u64::try_from(complete.len()).expect("offset"))
        );
    }

    #[test]
    fn a_torn_frame_inside_a_multi_byte_character_stays_readable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = log_path(&dir);
        let good = frame(
            1,
            SessionEvent::UserMessage {
                text: "café 😀".to_owned(),
            },
        );
        let complete = body(std::slice::from_ref(&good));
        let tail = frame(
            2,
            SessionEvent::TitleSet {
                title: "😀".to_owned(),
            },
        )
        .encode()
        .expect("encode");
        let mut torn = complete.clone();
        torn.push_str(&tail);
        // Cutting the encoded body mid-character leaves invalid UTF-8 behind.
        let cut = torn.len().saturating_sub(3);
        let mut bytes = torn.into_bytes();
        bytes.truncate(cut);
        write_log(&path, &complete);
        std::fs::write(&path, &bytes).expect("overwrite");

        let read = read_log(&path).expect("read");
        assert_eq!(read.events, vec![good]);
        assert_eq!(
            read.truncated_at,
            Some(u64::try_from(complete.len()).expect("offset"))
        );
    }

    #[test]
    fn the_time_of_the_last_frame_is_read_from_the_end() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = log_path(&dir);
        assert_eq!(last_written(&path), None);
        write_log(&path, "");
        assert_eq!(last_written(&path), None);

        let mut large = frame(
            2,
            SessionEvent::UserMessage {
                text: "x".repeat(200_000),
            },
        );
        large.timestamp_ms = 222;
        let mut small = message(3);
        small.timestamp_ms = 333;
        // Nothing before the last frame is looked at, so it need not be sound.
        let front = "not a frame\n".repeat(10_000);
        for (last, written) in [(&large, 222), (&small, 333)] {
            let whole = format!("{front}{}", body(std::slice::from_ref(last)));
            write_log(&path, &whole);
            assert_eq!(last_written(&path), Some(written));
            // A frame cut short at the end does not count.
            write_log(&path, &format!("{whole}{{\"schema\":1,\"se"));
            assert_eq!(last_written(&path), Some(written));
        }
        write_log(&path, &body(std::slice::from_ref(&small)));
        assert_eq!(last_written(&path), Some(333));
    }

    #[test]
    fn an_invalid_utf8_line_is_reported_as_corruption() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = log_path(&dir);
        let frames = [message(1)];
        let mut bytes = body(&frames).into_bytes();
        bytes.splice(2..2, [0xFF_u8, 0xFE]);
        write_log(&path, "\n");
        std::fs::write(&path, &bytes).expect("overwrite");

        let err = read_log(&path).expect_err("rejected");
        assert_eq!(err.code(), ErrorCode::CorruptRecord);
        assert_eq!(err.detail().invariant.as_deref(), Some("frame_encoding"));
    }

    #[test]
    fn a_blank_line_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = log_path(&dir);
        write_log(&path, "\n");

        let err = read_log(&path).expect_err("rejected");
        assert_eq!(err.detail().invariant.as_deref(), Some("frame_encoding"));
    }

    #[test]
    fn an_empty_or_missing_log_reads_as_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = log_path(&dir);
        write_log(&path, "");
        let read = read_log(&path).expect("read");
        assert!(read.is_empty());
        assert!(!read.is_truncated());

        std::fs::remove_file(&path).expect("remove");
        let missing = read_log(&path).expect("read");
        assert!(missing.is_empty());
    }

    #[test]
    fn a_log_at_the_size_boundary_reads_and_one_byte_past_it_does_not() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = log_path(&dir);
        let limit = 160_u64;

        let base = message(1).encode().expect("encode");
        let padding = " ".repeat(
            usize::try_from(limit)
                .expect("limit")
                .saturating_sub(base.len())
                .saturating_sub(1),
        );
        let line = format!("{base}{padding}");
        assert_eq!(u64::try_from(line.len() + 1).expect("len"), limit);

        write_log(&path, &format!("{line}\n"));
        let read = read_log_limited(&path, limit).expect("at the limit");
        assert_eq!(read.len(), 1);

        write_log(&path, &format!("{line} \n"));
        let err = read_log_limited(&path, limit).expect_err("over the limit");
        assert_eq!(err.code(), ErrorCode::TooLarge);
        assert_eq!(err.detail().invariant.as_deref(), Some("log_size"));
    }

    #[test]
    fn log_growth_after_metadata_is_bounded_and_reports_a_size_error() {
        struct GrowingLog<'a> {
            file: std::fs::File,
            path: &'a Utf8Path,
            grew: bool,
            bytes_read: usize,
        }

        impl Read for GrowingLog<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                if !self.grew {
                    use std::io::Write;

                    let mut writer = std::fs::OpenOptions::new().append(true).open(self.path)?;
                    writer.write_all(&[b' '; 4096])?;
                    self.grew = true;
                }
                let count = self.file.read(buffer)?;
                self.bytes_read += count;
                Ok(count)
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let path = log_path(&dir);
        write_log(&path, &body(&[message(1)]));
        let meta = std::fs::symlink_metadata(&path).expect("metadata");
        check_private(&path, &meta).expect("private log");
        let limit = meta.len();
        let mut reader = GrowingLog {
            file: std::fs::File::open(&path).expect("open log"),
            path: &path,
            grew: false,
            bytes_read: 0,
        };

        let err = read_log_bytes_capped(&mut reader, limit).expect_err("growth exceeds limit");
        assert!(reader.grew);
        assert_eq!(
            reader.bytes_read,
            usize::try_from(limit + 1).expect("limit")
        );
        assert!(std::fs::metadata(&path).expect("grown metadata").len() > limit + 1);
        assert_eq!(err.code(), ErrorCode::TooLarge);
        assert_eq!(err.field(), Some("event_log"));
        assert_eq!(err.detail().invariant.as_deref(), Some("log_size"));
        assert_eq!(err.detail().observed, Some((limit + 1).to_string()));
    }

    #[test]
    fn capped_log_reads_preserve_empty_and_exact_limit_logs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = log_path(&dir);
        write_log(&path, "");
        assert!(read_log_limited(&path, 0).expect("empty read").is_empty());
        assert_eq!(
            salvage_log_limited(&path, 0)
                .expect("empty salvage")
                .salvaged(),
            0
        );

        let frames = vec![message(1)];
        let contents = body(&frames);
        write_log(&path, &contents);
        let exact_limit = u64::try_from(contents.len()).expect("length");
        for limit in [exact_limit, u64::MAX] {
            assert_eq!(read_log_limited(&path, limit).expect("read").events, frames);
            let salvage = salvage_log_limited(&path, limit).expect("salvage");
            assert_eq!(salvage.events, frames);
            assert!(salvage.stop.is_none());
        }
        for limit in [0, exact_limit - 1] {
            let read_error = read_log_limited(&path, limit).expect_err("oversize read");
            let salvage_error = salvage_log_limited(&path, limit).expect_err("oversize salvage");
            assert_eq!(read_error, salvage_error);
            assert_eq!(read_error.code(), ErrorCode::TooLarge);
            assert_eq!(read_error.field(), Some("event_log"));
            assert_eq!(read_error.detail().invariant.as_deref(), Some("log_size"));
        }
    }

    #[test]
    fn an_oversize_frame_is_rejected_before_it_is_appended() {
        let current = MAX_LOG_BYTES.saturating_sub(10);
        check_log_capacity(current, 10).expect("at the cap");
        let err = check_log_capacity(current, 11).expect_err("over the cap");
        assert_eq!(err.code(), ErrorCode::TooLarge);
        assert_eq!(err.detail().observed.as_deref(), Some("268435457"));

        let err = check_log_capacity(u64::MAX, 1).expect_err("saturated");
        assert_eq!(err.code(), ErrorCode::TooLarge);
    }

    #[test]
    fn a_frame_past_the_production_frame_cap_is_rejected_on_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = log_path(&dir);
        let line = "x".repeat(MAX_FRAME_BYTES.saturating_add(1));
        write_log(&path, &format!("{line}\n"));

        let err = read_log(&path).expect_err("rejected");
        assert_eq!(err.code(), ErrorCode::TooLarge);
        assert_eq!(err.detail().invariant.as_deref(), Some("frame_size"));
    }

    #[test]
    fn salvaging_a_gap_keeps_the_prefix_and_counts_the_rest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = log_path(&dir);
        write_log(
            &path,
            &body(&[message(1), message(2), message(4), message(5)]),
        );

        let salvage = salvage_log(&path).expect("salvage");
        assert_eq!(salvage.events, vec![message(1), message(2)]);
        assert_eq!(salvage.salvaged(), 2);
        assert_eq!(salvage.dropped_frames, 2);
        assert!(salvage.dropped_bytes > 0);
        assert!(!salvage.is_torn());
        let defect = salvage.defect().expect("defect");
        assert!(defect.message().contains("missing event 3"));
        assert!(salvage.clone().into_read().is_err());
    }

    #[test]
    fn salvaging_a_torn_tail_reports_it_as_torn() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = log_path(&dir);
        let complete = body(&[message(1)]);
        let torn = format!("{complete}{}", message(2).encode().expect("encode"));
        let torn = &torn[..torn.len().saturating_sub(4)];
        write_log(&path, torn);

        let salvage = salvage_log(&path).expect("salvage");
        assert!(salvage.is_torn());
        assert!(salvage.defect().is_none());
        assert_eq!(salvage.dropped_frames, 1);
        assert_eq!(salvage.salvaged(), 1);
        let read = salvage.into_read().expect("read");
        assert_eq!(read.events, vec![message(1)]);
    }

    #[cfg(unix)]
    #[test]
    fn a_widened_log_file_is_refused() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = log_path(&dir);
        write_log(&path, &body(&[message(1)]));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("widen");
        let err = read_log(&path).expect_err("refused");
        assert_eq!(err.code(), ErrorCode::UnsafePath);
    }

    #[test]
    fn a_sequence_number_parses_from_an_arbitrary_fragment() {
        assert_eq!(
            observed_seq("{\"schema\":1,\"seq\":412,\"x\":1}"),
            Some(412)
        );
        assert_eq!(observed_seq("{\"seq\":412}"), None);
        assert_eq!(observed_seq("junk"), None);
    }

    #[test]
    fn a_session_id_is_usable_as_a_directory_name() {
        let id = rune_core::id::SessionId::from_str("abcdefghijkl").expect("id");
        assert_eq!(id.as_str(), "abcdefghijkl");
    }
}

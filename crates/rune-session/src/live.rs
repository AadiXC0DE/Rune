//! What a session is doing, as another process can tell.
//!
//! Three things answer it, each only what it can know:
//!
//! - the writer lock says whether a process has the session open. The system
//!   releases it when that process dies, however it dies, so a killed writer
//!   or a process id used again never looks alive;
//! - the holder record beside it says what that process does now: working,
//!   waiting for the user, or idle. It means nothing without the lock;
//! - the log says how the last turn ended.
//!
//! The record is overwritten in place, in a file already open and without a
//! sync, because it is written while a turn runs and is worthless once the
//! process is gone. A failure to write it is dropped for the same reason.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Seek as _, SeekFrom, Write as _};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use camino::Utf8Path;
use rune_core::error::{ErrorCode, Result, RuneError};
use serde::{Deserialize, Serialize};

use crate::event::{SessionEvent, now_millis};
use crate::store::{
    HOLDER_FILE, LOCK_FILE, LockHolder, Metadata, damaged_metadata, read_metadata, recover_hint,
};

/// Size every record is padded to, so one write replaces the whole of the last.
const RECORD_BYTES: usize = 1024;

/// Longest note, in characters.
pub const NOTE_CHARS: usize = 160;

/// Attempts to read a record that was caught while it was being replaced.
const READ_ATTEMPTS: u32 = 10;

/// Why a session that was cut off says it stopped.
pub const CUT_OFF: &str = "Rune was closed before it finished";

/// Which way of running Rune this process is, shown to say where a session is.
static PLACE: OnceLock<&'static str> = OnceLock::new();

/// Names the way this process runs sessions, such as `terminal` or `editor`.
/// The first name given stays.
pub fn set_place(place: &'static str) {
    let _ = PLACE.set(place);
}

/// Where a session stands.
///
/// In the order an overview lists them: what needs the user comes first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// It asked the user something and cannot go on without the answer.
    Waiting,
    /// A turn is running.
    Working,
    /// A turn waits until a limit of its provider resets and goes on by itself.
    WaitingForLimit,
    /// The last turn ended on an error.
    Failed,
    /// The last turn was stopped, or its process ended in the middle of it.
    Stopped,
    /// The last turn finished.
    Done,
    /// Nothing was asked of it yet.
    New,
    /// Its log cannot be read, and the note says what helps.
    Damaged,
}

impl State {
    /// The word every screen uses.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Waiting | Self::WaitingForLimit => "waiting",
            Self::Working => "working",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::Done => "done",
            Self::New => "new",
            Self::Damaged => "damaged",
        }
    }

    /// Whether a turn is under way.
    #[must_use]
    pub const fn is_live(self) -> bool {
        matches!(self, Self::Waiting | Self::Working | Self::WaitingForLimit)
    }
}

/// What the process holding a session does.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Doing {
    Idle,
    Working,
    Waiting,
    /// Written as the last word of a run whose failure the log may not hold,
    /// as when the disk was full. Kept after the process ends.
    Failed,
}

/// The holder record: who holds the lock, and what it does.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub(crate) struct Record {
    #[serde(flatten)]
    pub(crate) holder: LockHolder,
    /// Absent in a record of a version that did not write it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    doing: Option<Doing>,
    /// What it asks the user, or why it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    /// While it works: until when it waits for a limit to reset, in milliseconds
    /// since the epoch. A version that does not know this calls it working.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    until_ms: Option<u64>,
    /// The way of running Rune it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    place: Option<String>,
    /// When `doing` last changed, in milliseconds since the epoch.
    #[serde(default)]
    changed_ms: u64,
    /// How often it changed, which tells apart what a clock cannot.
    #[serde(default)]
    changes: u64,
}

impl Record {
    pub(crate) fn new(holder: LockHolder) -> Self {
        Self {
            changed_ms: holder.since_ms,
            holder,
            doing: Some(Doing::Idle),
            note: None,
            until_ms: None,
            place: PLACE.get().map(|place| (*place).to_owned()),
            changes: 0,
        }
    }

    /// Whether a holder that ended left this behind on purpose.
    pub(crate) fn is_last_word(&self) -> bool {
        self.doing == Some(Doing::Failed)
    }

    /// The record as it is written, padded so that the next one covers it.
    pub(crate) fn encode(&self) -> Option<String> {
        let mut text = serde_json::to_string(self).ok()?;
        if text.len() > RECORD_BYTES {
            text = serde_json::to_string(&Self {
                note: None,
                ..self.clone()
            })
            .ok()?;
        }
        text.extend(std::iter::repeat_n(
            ' ',
            RECORD_BYTES.saturating_sub(text.len()),
        ));
        Some(text)
    }
}

/// Reads the holder record of a session directory.
fn read_record(dir: &Utf8Path) -> Option<Record> {
    for attempt in 0..READ_ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let text = std::fs::read_to_string(dir.join(HOLDER_FILE)).ok()?;
        if text.is_empty() {
            return None;
        }
        if let Ok(record) = serde_json::from_str(&text) {
            return Some(record);
        }
    }
    None
}

/// Whether a process holds the writer lock of a session directory now.
///
/// Tried rather than looked up, so the answer is the system's. A lock that
/// cannot be tried reads as not held: a session is never called busy on a guess.
pub(crate) fn is_open(dir: &Utf8Path) -> bool {
    File::open(dir.join(LOCK_FILE))
        .is_ok_and(|lock| matches!(lock.try_lock_shared(), Err(TryLockError::WouldBlock)))
}

/// Makes text fit for a record: secrets masked, then one line, then cut.
///
/// Masked first, because half a secret matches nothing.
#[must_use]
pub fn note(text: &str, secrets: &[String]) -> String {
    let known = rune_net::redact::redact_credentials(text, secrets);
    let masked = rune_net::redact::redact(&known);
    let mut out = String::new();
    let words = masked
        .split(|ch: char| ch.is_whitespace() || ch.is_control())
        .filter(|word| !word.is_empty());
    for word in words {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    if out.chars().count() > NOTE_CHARS {
        out = out.chars().take(NOTE_CHARS.saturating_sub(3)).collect();
        out.push_str("...");
    }
    out
}

/// The question an approval puts to the user, in words.
#[must_use]
pub fn approval_question(tool: &str, target: &str) -> String {
    match tool {
        "shell" => format!("run {target}?"),
        "write_file" | "edit_file" | "apply_patch" | "rename_file" | "create_directory" => {
            format!("change {target}?")
        }
        "read_file" | "grep_files" | "glob_files" => format!("read {target}?"),
        "web_fetch" | "web_fetch_private" => format!("open {target}?"),
        _ if target.is_empty() || target == tool => format!("use {tool}?"),
        _ => format!("use {tool} on {target}?"),
    }
}

#[derive(Debug)]
struct Inner {
    /// Closed once the lock is released: the record is then another's.
    file: Option<File>,
    record: Record,
    /// Questions the user has not answered, oldest first.
    asked: Vec<(u64, String)>,
    /// Number of the next question.
    next: u64,
}

impl Inner {
    /// Writes what is going on now, when it changed.
    fn publish(&mut self, doing: Doing, note: Option<String>) {
        self.publish_until(doing, note, None);
    }

    fn publish_until(&mut self, doing: Doing, note: Option<String>, until_ms: Option<u64>) {
        let record = &self.record;
        if record.doing == Some(doing) && record.note == note && record.until_ms == until_ms {
            return;
        }
        self.record.doing = Some(doing);
        self.record.note = note;
        self.record.until_ms = until_ms;
        self.record.changed_ms = now_millis();
        self.record.changes = self.record.changes.wrapping_add(1);
        if let (Some(file), Some(text)) = (&mut self.file, self.record.encode()) {
            let _ = file
                .seek(SeekFrom::Start(0))
                .and_then(|_| file.write_all(text.as_bytes()));
        }
    }
}

/// Says what the process holding a session does. Clones share one record.
#[derive(Clone, Debug)]
pub struct Activity(Arc<Mutex<Inner>>);

impl Activity {
    /// Opens the record a new holder wrote into `dir`.
    pub(crate) fn open(dir: &Utf8Path, record: Record) -> Self {
        Self(Arc::new(Mutex::new(Inner {
            file: OpenOptions::new()
                .write(true)
                .open(dir.join(HOLDER_FILE))
                .ok(),
            record,
            asked: Vec::new(),
            next: 0,
        })))
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Follows an event about to be written to the log, or just written.
    pub(crate) fn follow(&self, event: Turn) {
        match event {
            Turn::Begins => self.lock().publish(Doing::Working, None),
            Turn::Ended => self.lock().publish(Doing::Idle, None),
        }
    }

    /// Shows the session as waiting for the user until the guard is dropped.
    ///
    /// `question` is masked with `secrets` before it is written. Several
    /// questions can be open at once; the newest is shown.
    #[must_use]
    pub fn waiting(&self, question: &str, secrets: &[String]) -> Waiting {
        let question = note(question, secrets);
        let mut inner = self.lock();
        let number = inner.next;
        inner.next = number.wrapping_add(1);
        inner.asked.push((number, question.clone()));
        inner.publish(Doing::Waiting, Some(question));
        drop(inner);
        Waiting {
            activity: self.clone(),
            number,
        }
    }

    /// Shows the turn as waiting for a limit to reset until this moment, in
    /// milliseconds since the epoch, or as working again.
    pub fn waits_until(&self, until_ms: Option<u64>) {
        self.lock().publish_until(Doing::Working, None, until_ms);
    }

    /// Leaves word of a failure that ends the process, for when the log could
    /// not be told. A run that was cancelled leaves none: it was stopped.
    pub fn failed(&self, error: &RuneError) {
        if error.code() != ErrorCode::Cancelled {
            let reason = note(error.message(), &[]);
            self.lock().publish(Doing::Failed, Some(reason));
        }
    }

    /// Stops writing, before the lock is released. Returns whether the record
    /// is to be kept.
    pub(crate) fn close(&self) -> bool {
        let mut inner = self.lock();
        inner.file = None;
        inner.record.is_last_word()
    }
}

/// The part of a turn's life the record follows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Turn {
    Begins,
    Ended,
}

impl Turn {
    pub(crate) const fn of(event: &SessionEvent) -> Option<Self> {
        match event {
            SessionEvent::TurnStarted { .. } => Some(Self::Begins),
            SessionEvent::TurnFinished { .. }
            | SessionEvent::TurnCancelled { .. }
            | SessionEvent::TurnFailed { .. }
            | SessionEvent::TurnInterrupted { .. } => Some(Self::Ended),
            _ => None,
        }
    }
}

/// A question the user has not answered yet; see [`Activity::waiting`].
#[derive(Debug)]
pub struct Waiting {
    activity: Activity,
    number: u64,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let mut inner = self.activity.lock();
        inner.asked.retain(|(number, _)| *number != self.number);
        // A turn that ended meanwhile has said so, and that stands.
        if inner.record.doing == Some(Doing::Waiting) {
            match inner.asked.last().map(|(_, question)| question.clone()) {
                Some(question) => inner.publish(Doing::Waiting, Some(question)),
                None => inner.publish(Doing::Working, None),
            }
        }
    }
}

/// What the small files of a session say, without reading its log.
///
/// Two equal glances of a session at rest mean its log has not gained a turn
/// from a process this version knows how to follow.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Glance {
    /// Whether a process has the session open.
    pub open: bool,
    record: Option<Record>,
}

impl Glance {
    /// Looks at a session directory.
    #[must_use]
    pub fn at(dir: &Utf8Path) -> Self {
        // A session closed cleanly has no record, so its lock is left alone.
        let Some(record) = read_record(dir) else {
            return Self::default();
        };
        if !is_open(dir) {
            return Self {
                open: false,
                record: Some(record).filter(Record::is_last_word),
            };
        }
        Self {
            open: true,
            // Read again: the first may be that of a holder that has gone.
            record: read_record(dir),
        }
    }

    /// The process that has the session open.
    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        self.record
            .as_ref()
            .filter(|_| self.open)
            .map(|record| record.holder.pid)
    }

    /// The way of running Rune that has the session open.
    #[must_use]
    pub fn place(&self) -> Option<&str> {
        self.record.as_ref().filter(|_| self.open)?.place.as_deref()
    }

    /// Where a turn under way stands, or `None` when the log has to say.
    #[must_use]
    pub fn live(&self) -> Option<Status> {
        let record = self.record.as_ref().filter(|_| self.open)?;
        let state = match record.doing? {
            Doing::Waiting => State::Waiting,
            Doing::Working if record.until_ms.is_some() => State::WaitingForLimit,
            Doing::Working => State::Working,
            Doing::Idle | Doing::Failed => return None,
        };
        Some(Status {
            state,
            note: record.note.clone(),
            since_ms: Some(record.changed_ms),
            until_ms: record.until_ms,
        })
    }

    /// Where the session stands, given what its log adds up to.
    #[must_use]
    pub fn status(&self, log: &Metadata) -> Status {
        if let Some(live) = self.live() {
            return live;
        }
        let ending = log.ending.status((log.events > 0).then_some(log.last_ms));
        let cut_off = ending.state == State::Stopped && ending.note.is_some();
        match &self.record {
            // An earlier version holds it and does not say what it does.
            Some(record) if cut_off && self.open && record.doing.is_none() => Status {
                state: State::Working,
                note: None,
                since_ms: ending.since_ms,
                until_ms: None,
            },
            Some(record) if cut_off && record.is_last_word() => Status {
                state: State::Failed,
                note: record.note.clone(),
                since_ms: Some(record.changed_ms),
                until_ms: None,
            },
            _ => ending,
        }
    }
}

/// Reads a session with where it stands.
///
/// The session can move on between the reads. The record comes first, so a turn
/// that ends meanwhile is at worst still called working. A turn that begins, or
/// a holder that comes or goes, would make it look cut off: that is only
/// believed when the record has not changed since.
pub fn look(dir: &Utf8Path) -> Result<(Metadata, Glance, Status)> {
    let mut glance = Glance::at(dir);
    loop {
        let log = match read_metadata(dir) {
            Err(error) if error.code() == ErrorCode::CorruptRecord => {
                let log = damaged_metadata(dir)?;
                let status = Status {
                    state: State::Damaged,
                    note: Some(recover_hint(&log.id)),
                    since_ms: Some(log.last_ms),
                    until_ms: None,
                };
                return Ok((log, glance, status));
            }
            read => read?,
        };
        let status = glance.status(&log);
        if status.state == State::Stopped {
            let again = Glance::at(dir);
            if again != glance {
                glance = again;
                continue;
            }
        }
        return Ok((log, glance, status));
    }
}

/// Where a session stands.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Status {
    /// The state.
    pub state: State,
    /// What it asks, why it failed, or why it stopped, in one line.
    pub note: Option<String>,
    /// When it came to this, in milliseconds since the epoch.
    pub since_ms: Option<u64>,
    /// When it goes on, when it waits for a limit.
    pub until_ms: Option<u64>,
}

/// How the last turn in a log ended, as far as the log has been followed.
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ending {
    /// There was no turn.
    #[default]
    None,
    /// It has begun and the log has no ending of it.
    Open,
    /// The same, and the last thing said in it is an answer. Older runs wrote no
    /// ending when they succeeded, so it is one if nothing follows.
    Answered,
    /// It finished.
    Done,
    /// It was cancelled.
    Cancelled,
    /// It is known to have been cut off.
    CutOff,
    /// It failed, for this reason.
    Failed(String),
}

impl Ending {
    /// Takes the next event of the log into account.
    pub(crate) fn follow(&mut self, event: &SessionEvent) {
        *self = match event {
            SessionEvent::TurnStarted { .. } => Self::Open,
            SessionEvent::TurnFinished { .. } => Self::Done,
            SessionEvent::TurnCancelled { .. }
            | SessionEvent::TurnFailed {
                code: ErrorCode::Cancelled,
                ..
            } => Self::Cancelled,
            SessionEvent::TurnFailed { message, .. } => Self::Failed(note(message, &[])),
            SessionEvent::TurnInterrupted { .. } => Self::CutOff,
            SessionEvent::AssistantMessage { .. } if *self == Self::Open => Self::Answered,
            SessionEvent::UserMessage { .. }
            | SessionEvent::AssistantDelta { .. }
            | SessionEvent::ToolCall { .. }
            | SessionEvent::ToolResult { .. }
                if *self == Self::Answered =>
            {
                Self::Open
            }
            _ => return,
        };
    }

    /// What it says of a session last written to at `since_ms`.
    fn status(&self, since_ms: Option<u64>) -> Status {
        let (state, note) = match self {
            Self::None => (State::New, None),
            Self::Open | Self::CutOff => (State::Stopped, Some(CUT_OFF.to_owned())),
            Self::Answered | Self::Done => (State::Done, None),
            Self::Cancelled => (State::Stopped, None),
            Self::Failed(reason) => (State::Failed, Some(reason.clone())),
        };
        Status {
            state,
            note,
            since_ms,
            until_ms: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::SessionStore;
    use camino::Utf8PathBuf;
    use rune_core::id::SessionId;
    use rune_core::paths::Paths;

    fn store(root: &tempfile::TempDir) -> SessionStore {
        let base = |name: &str| Utf8PathBuf::from_path_buf(root.path().join(name)).expect("utf8");
        let paths = Paths {
            config_root: base("config"),
            state_root: base("state"),
            data_root: base("data"),
        };
        SessionStore::create(&paths, &SessionId::generate()).expect("create")
    }

    fn seen(dir: &Utf8Path) -> Status {
        look(dir).expect("log").2
    }

    fn failed(code: ErrorCode, message: &str) -> SessionEvent {
        SessionEvent::TurnFailed {
            turn: 1,
            code,
            message: message.to_owned(),
        }
    }

    #[test]
    fn the_state_follows_the_turn_and_survives_a_clean_exit() {
        let root = tempfile::tempdir().expect("temp");
        let store = store(&root);
        let dir = store.dir().to_owned();
        assert_eq!(seen(&dir).state, State::New);
        store
            .append(SessionEvent::TurnStarted { turn: 1 })
            .expect("append");
        assert_eq!(seen(&dir).state, State::Working);
        store
            .append(SessionEvent::TurnFinished { turn: 1 })
            .expect("append");
        assert_eq!(seen(&dir).state, State::Done);
        assert!(Glance::at(&dir).open);
        drop(store);
        assert_eq!(seen(&dir).state, State::Done);
        assert_eq!(Glance::at(&dir), Glance::default());
    }

    #[test]
    fn a_turn_nobody_runs_any_more_is_stopped_whatever_its_record_says() {
        let root = tempfile::tempdir().expect("temp");
        let store = store(&root);
        let dir = store.dir().to_owned();
        store
            .append(SessionEvent::TurnStarted { turn: 1 })
            .expect("append");
        let record = std::fs::read(dir.join(HOLDER_FILE)).expect("record");
        drop(store);
        // As a killed process leaves it. The process id is that of a process
        // that runs, as an id used again after a restart would be.
        std::fs::write(dir.join(HOLDER_FILE), &record).expect("record");
        let status = seen(&dir);
        assert_eq!(status.state, State::Stopped);
        assert_eq!(status.note.as_deref(), Some(CUT_OFF));

        // Opened again and left alone, it is still not working.
        let again = SessionStore::open(&dir).expect("open");
        assert!(Glance::at(&dir).open);
        assert_eq!(seen(&dir).state, State::Stopped);
        drop(again);
    }

    #[test]
    fn a_reader_never_catches_a_busy_session_between_two_states() {
        let root = tempfile::tempdir().expect("temp");
        let store = store(&root);
        let dir = store.dir().to_owned();
        store
            .append(SessionEvent::TurnStarted { turn: 1 })
            .expect("append");
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    while !done.load(std::sync::atomic::Ordering::Relaxed) {
                        let status = seen(&dir);
                        assert_ne!(status.state, State::Stopped, "{status:?}");
                    }
                });
            }
            for turn in 1..300 {
                store
                    .append_unsynced([SessionEvent::TurnFinished { turn }])
                    .expect("append");
                // Long enough at rest for the reader to find it so.
                std::thread::sleep(std::time::Duration::from_micros(100));
                store
                    .append_unsynced([SessionEvent::TurnStarted {
                        turn: turn.saturating_add(1),
                    }])
                    .expect("append");
            }
            done.store(true, std::sync::atomic::Ordering::Relaxed);
        });
    }

    #[test]
    fn waiting_lasts_until_the_last_question_is_answered() {
        let root = tempfile::tempdir().expect("temp");
        let store = store(&root);
        let dir = store.dir().to_owned();
        store
            .append(SessionEvent::TurnStarted { turn: 1 })
            .expect("append");
        let first = store.activity().waiting("run one?", &[]);
        let second = store.activity().waiting("run two?", &[]);
        assert_eq!(seen(&dir).state, State::Waiting);
        assert_eq!(seen(&dir).note.as_deref(), Some("run two?"));
        drop(second);
        assert_eq!(seen(&dir).note.as_deref(), Some("run one?"));
        drop(first);
        assert_eq!(seen(&dir).state, State::Working);
        assert_eq!(seen(&dir).note, None);

        // A question still open when the turn ends does not bring it back.
        let late = store.activity().waiting("run three?", &[]);
        store
            .append(SessionEvent::TurnCancelled { turn: 1 })
            .expect("append");
        drop(late);
        assert_eq!(seen(&dir).state, State::Stopped);
        assert_eq!(seen(&dir).note, None);
    }

    #[test]
    fn a_handle_kept_past_the_lock_never_writes_on_the_next_holder() {
        let root = tempfile::tempdir().expect("temp");
        let store = store(&root);
        let dir = store.dir().to_owned();
        let old = store.activity();
        drop(store);
        let next = SessionStore::open(&dir).expect("open");
        let question = old.waiting("run something?", &[]);
        assert_eq!(seen(&dir).state, State::New);
        drop(question);
        drop(next);
    }

    #[test]
    fn an_ending_the_log_could_not_take_is_kept_as_the_last_word() {
        let root = tempfile::tempdir().expect("temp");
        let store = store(&root);
        let dir = store.dir().to_owned();
        store
            .append(SessionEvent::TurnStarted { turn: 1 })
            .expect("append");
        store.activity().failed(&RuneError::new(
            ErrorCode::IoFailure,
            "no space left on device",
        ));
        drop(store);
        let status = seen(&dir);
        assert_eq!(status.state, State::Failed);
        assert_eq!(status.note.as_deref(), Some("no space left on device"));

        // It is no crash, and the next holder starts afresh.
        let next = SessionStore::open(&dir).expect("open");
        assert_eq!(next.took_over(), None);
        next.append(SessionEvent::TurnStarted { turn: 2 })
            .expect("append");
        assert_eq!(seen(&dir).state, State::Working);
        next.append(SessionEvent::TurnFinished { turn: 2 })
            .expect("append");
        drop(next);
        assert_eq!(seen(&dir).state, State::Done);
    }

    #[test]
    fn the_log_says_how_a_turn_ended() {
        let root = tempfile::tempdir().expect("temp");
        let store = store(&root);
        let dir = store.dir().to_owned();
        store
            .append(failed(ErrorCode::TransportFailure, "the key was refused"))
            .expect("append");
        assert_eq!(seen(&dir).state, State::Failed);
        assert_eq!(seen(&dir).note.as_deref(), Some("the key was refused"));
        store
            .append(failed(ErrorCode::Cancelled, "stopped by SIGTERM"))
            .expect("append");
        assert_eq!(seen(&dir).state, State::Stopped);
        assert_eq!(seen(&dir).note, None);

        // An older run that succeeded wrote no ending.
        for event in [
            SessionEvent::TurnStarted { turn: 2 },
            SessionEvent::AssistantMessage {
                turn: 2,
                text: "done".to_owned(),
            },
            SessionEvent::UsageRecorded {
                input_tokens: 1,
                output_tokens: 1,
            },
        ] {
            store.append(event).expect("append");
        }
        assert_eq!(
            Glance::default().status(&store.metadata()).state,
            State::Done
        );
    }

    #[test]
    fn a_holder_of_an_earlier_version_is_read_from_its_log() {
        let root = tempfile::tempdir().expect("temp");
        let store = store(&root);
        let dir = store.dir().to_owned();
        store
            .append(SessionEvent::TurnStarted { turn: 1 })
            .expect("append");
        std::fs::write(dir.join(HOLDER_FILE), r#"{"pid":7,"since_ms":1}"#).expect("record");
        assert_eq!(seen(&dir).state, State::Working);
        assert_eq!(Glance::at(&dir).pid(), Some(7));
        store
            .append(SessionEvent::TurnFinished { turn: 1 })
            .expect("append");
        std::fs::write(dir.join(HOLDER_FILE), r#"{"pid":7,"since_ms":1}"#).expect("record");
        assert_eq!(seen(&dir).state, State::Done);
    }

    #[test]
    fn a_note_is_one_masked_line() {
        let secret = "correct-horse-battery".to_owned();
        let long = format!(
            "run deploy --with {secret}\n  && curl -H 'x: sk-abcdefghijklmnop1234567890'\u{1b}[31m {}?",
            "word ".repeat(60)
        );
        let line = note(&long, std::slice::from_ref(&secret));
        assert!(!line.contains(&secret), "{line}");
        assert!(!line.contains("abcdefghijklmnop"), "{line}");
        assert!(line.starts_with("run deploy --with [redacted"), "{line}");
        assert!(!line.contains(char::is_control), "{line}");
        assert_eq!(line.chars().count(), NOTE_CHARS);
        assert!(line.ends_with("..."));
    }

    #[test]
    fn a_long_note_in_any_script_still_makes_a_whole_record() {
        let record = Record {
            note: Some("\u{1f600}\"".repeat(NOTE_CHARS)),
            ..Record::new(LockHolder {
                pid: 1,
                host: None,
                since_ms: 1,
            })
        };
        let text = record.encode().expect("encoded");
        assert_eq!(text.len(), RECORD_BYTES);
        serde_json::from_str::<Record>(&text).expect("valid");
    }
}

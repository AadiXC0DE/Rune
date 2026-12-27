//! The children a turn has started, kept where the terminal can read them.
//!
//! A child runs inside one `subagent` call, and its own events never reach the
//! parent's transcript. The board is where the terminal finds out what each
//! child is doing while it runs: its state, time and tokens, the newest part of
//! its transcript, and the handles that stop or steer it.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rune_agent::{Cancellation, SteeringQueue};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_term::transcript::{Entry, Speaker};

/// Most bytes of transcript kept for one child; the oldest entries go first.
pub const TRANSCRIPT_BYTES: usize = 256 * 1024;

/// Where a child is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AgentState {
    /// Working.
    Running,
    /// Waiting for the user to answer an approval it raised.
    Approval,
    /// Finished with a result.
    Done,
    /// Ended on an error.
    Failed,
    /// Stopped by the user.
    Stopped,
}

impl AgentState {
    /// The word the picker shows.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Approval => "approval",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }

    /// Whether the child is still working.
    #[must_use]
    pub const fn is_live(self) -> bool {
        matches!(self, Self::Running | Self::Approval)
    }

    /// The verb an accessible notice ends a child with.
    const fn ended(self) -> &'static str {
        match self {
            Self::Running | Self::Approval | Self::Done => "finished",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }
}

/// What the picker shows for one child.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AgentRow {
    /// Ordinal of the child in this session.
    pub seq: u64,
    /// Its name: the role and ordinal, or `child-` and the ordinal.
    pub name: String,
    /// The first line of its task.
    pub task: String,
    /// Where it is.
    pub state: AgentState,
    /// How long it ran, or has run so far.
    pub elapsed: Duration,
    /// Input and output tokens its requests used.
    pub tokens: u64,
    /// Its model and provider, when they are not the session's.
    pub runs_on: Option<String>,
}

impl AgentRow {
    /// `name  state  elapsed  tokens  model  task`, with the task cut to `width`.
    #[must_use]
    pub fn text(&self, width: usize) -> String {
        let mut head = format!(
            "{}  {}  {}  {}",
            called(&self.name),
            self.state.label(),
            elapsed_text(self.elapsed),
            token_text(self.tokens)
        );
        if let Some(runs_on) = &self.runs_on {
            head.push_str("  ");
            head.push_str(runs_on);
        }
        let room = width
            .saturating_sub(rune_term::width::str_width(&head))
            .saturating_sub(2);
        if self.task.is_empty() || room < 4 {
            return head;
        }
        let task = if rune_term::width::str_width(&self.task) > room {
            let (kept, _) = rune_term::width::truncate_to_width(&self.task, room.saturating_sub(3));
            format!("{kept}...")
        } else {
            self.task.clone()
        };
        format!("{head}  {task}")
    }

    /// The accessible line for a child that ended.
    #[must_use]
    pub fn ended_notice(&self) -> String {
        let runs_on = self.runs_on.as_ref();
        format!(
            "subagent {} {} ({}, {}{})",
            called(&self.name),
            self.state.ended(),
            elapsed_text(self.elapsed),
            token_text(self.tokens),
            runs_on.map_or(String::new(), |runs_on| format!(", {runs_on}"))
        )
    }
}

/// The accessible line for a child that started.
#[must_use]
pub fn started_notice(name: &str, task: &str) -> String {
    format!("subagent {} started: {}", called(name), first_line(task))
}

/// What a child is called on the screen: its number, or the name of its role with it.
#[must_use]
pub fn called(name: &str) -> &str {
    name.strip_prefix("child-").unwrap_or(name)
}

/// Whole seconds, minutes or hours, such as `12s`, `3m04s` or `1h02m`.
#[must_use]
pub fn elapsed_text(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs / 60) % 60)
    }
}

/// Tokens as the status line counts them, such as `850 tokens` or `3.4k tokens`.
#[must_use]
pub fn token_text(tokens: u64) -> String {
    format!("{} tokens", rune_term::footer::format_tokens(tokens))
}

/// The first non-blank line of `text`, trimmed and flattened.
fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

/// One child on the board.
#[derive(Debug)]
struct Agent {
    seq: u64,
    name: String,
    task: String,
    state: AgentState,
    started: Instant,
    ended: Option<Instant>,
    tokens: u64,
    runs_on: Option<String>,
    entries: VecDeque<Entry>,
    bytes: usize,
    /// Raised by every change to the transcript, so a viewer knows to redraw.
    version: u64,
    /// The speaker of the entry at the back while deltas still extend it.
    open: Option<Speaker>,
    cancellation: Cancellation,
    steering: Arc<SteeringQueue>,
}

impl Agent {
    fn row(&self, now: Instant) -> AgentRow {
        AgentRow {
            seq: self.seq,
            name: self.name.clone(),
            task: self.task.clone(),
            state: self.state,
            elapsed: self
                .ended
                .unwrap_or(now)
                .saturating_duration_since(self.started),
            tokens: self.tokens,
            runs_on: self.runs_on.clone(),
        }
    }

    /// Drops the oldest entries, then the front of the last one, until the
    /// transcript fits `cap` bytes.
    fn trim(&mut self, cap: usize) {
        while self.bytes > cap && self.entries.len() > 1 {
            if let Some(dropped) = self.entries.pop_front() {
                self.bytes = self.bytes.saturating_sub(dropped.text.len());
            }
        }
        if self.bytes > cap
            && let Some(last) = self.entries.back_mut()
        {
            let mut cut = last.text.len().saturating_sub(cap);
            while !last.text.is_char_boundary(cut) {
                cut = cut.saturating_add(1);
            }
            last.text.replace_range(..cut, "");
            self.bytes = last.text.len();
        }
    }
}

/// The children of the current turn, newest last.
///
/// Shared between the threads children run on and the terminal's input loop,
/// so every method takes the lock for its own duration only.
#[derive(Debug)]
pub struct Board {
    agents: Mutex<Vec<Agent>>,
    cap: usize,
    announce: AtomicBool,
}

impl Default for Board {
    fn default() -> Self {
        Self::new(TRANSCRIPT_BYTES)
    }
}

impl Board {
    /// A board keeping at most `cap` transcript bytes per child.
    #[must_use]
    pub fn new(cap: usize) -> Self {
        Self {
            agents: Mutex::new(Vec::new()),
            cap: cap.max(1),
            announce: AtomicBool::new(false),
        }
    }

    /// Sets whether a child's start and end are announced as notices, which
    /// accessible output uses in place of the footer chip and the picker.
    pub fn set_announce(&self, announce: bool) {
        self.announce.store(announce, Ordering::Relaxed);
    }

    /// Whether a child's start and end are announced as notices.
    #[must_use]
    pub fn announces(&self) -> bool {
        self.announce.load(Ordering::Relaxed)
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Agent>> {
        self.agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Runs `change` on one child, when it is on the board.
    fn with<R>(&self, seq: u64, change: impl FnOnce(&mut Agent) -> R) -> Option<R> {
        self.lock()
            .iter_mut()
            .find(|agent| agent.seq == seq)
            .map(change)
    }

    /// Adds a child that has just started.
    pub fn start(
        &self,
        seq: u64,
        name: &str,
        task: &str,
        cancellation: Cancellation,
        steering: Arc<SteeringQueue>,
    ) {
        let mut agents = self.lock();
        agents.retain(|agent| agent.seq != seq);
        agents.push(Agent {
            seq,
            name: name.to_owned(),
            task: first_line(task),
            state: AgentState::Running,
            started: Instant::now(),
            ended: None,
            tokens: 0,
            runs_on: None,
            entries: VecDeque::new(),
            bytes: 0,
            version: 0,
            open: None,
            cancellation,
            steering,
        });
    }

    /// Names the model and provider of a child that does not run on the session's.
    pub fn set_runs_on(&self, seq: u64, runs_on: &str) {
        self.with(seq, |agent| agent.runs_on = Some(runs_on.to_owned()));
    }

    /// Appends streamed text, extending the newest entry while the speaker is
    /// the same.
    pub fn text(&self, seq: u64, speaker: Speaker, delta: &str) {
        if delta.is_empty() {
            return;
        }
        let cap = self.cap;
        self.with(seq, |agent| {
            match agent.entries.back_mut() {
                Some(last) if agent.open == Some(speaker) => last.text.push_str(delta),
                _ => {
                    let entry = match speaker {
                        Speaker::Reasoning => Entry::reasoning(delta),
                        Speaker::User => Entry::user(delta),
                        Speaker::Tool => Entry::tool(delta),
                        Speaker::Notice => Entry::notice(delta),
                        Speaker::Assistant => Entry::assistant(delta),
                    };
                    agent.entries.push_back(entry);
                    agent.open = Some(speaker);
                }
            }
            agent.bytes = agent.bytes.saturating_add(delta.len());
            agent.version = agent.version.wrapping_add(1);
            agent.trim(cap);
        });
    }

    /// Appends a whole entry, such as a tool call.
    pub fn entry(&self, seq: u64, entry: Entry) {
        let cap = self.cap;
        self.with(seq, |agent| {
            agent.bytes = agent.bytes.saturating_add(entry.text.len());
            agent.entries.push_back(entry);
            agent.open = None;
            agent.version = agent.version.wrapping_add(1);
            agent.trim(cap);
        });
    }

    /// Adds the tokens of one request.
    pub fn tokens(&self, seq: u64, tokens: u64) {
        self.with(seq, |agent| {
            agent.tokens = agent.tokens.saturating_add(tokens);
        });
    }

    /// Moves a working child between running and waiting for approval. A child
    /// that has ended keeps its final state.
    pub fn set_waiting(&self, seq: u64, waiting: bool) {
        self.with(seq, |agent| {
            if agent.state.is_live() {
                agent.state = if waiting {
                    AgentState::Approval
                } else {
                    AgentState::Running
                };
            }
        });
    }

    /// Records how a child ended and returns its final row. A child the user
    /// stopped reads as stopped, whatever error its work ended on.
    pub fn finish(&self, seq: u64, state: AgentState) -> Option<AgentRow> {
        let now = Instant::now();
        self.with(seq, |agent| {
            if agent.state.is_live() {
                agent.state = if agent.cancellation.is_cancelled_here() {
                    AgentState::Stopped
                } else {
                    state
                };
                agent.ended = Some(now);
            }
            agent.open = None;
            agent.row(now)
        })
    }

    /// Every child, oldest first.
    #[must_use]
    pub fn rows(&self) -> Vec<AgentRow> {
        let now = Instant::now();
        self.lock().iter().map(|agent| agent.row(now)).collect()
    }

    /// How many children are still working.
    #[must_use]
    pub fn running(&self) -> usize {
        self.lock()
            .iter()
            .filter(|agent| agent.state.is_live())
            .count()
    }

    /// Whether the board holds no child.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// A child's name.
    #[must_use]
    pub fn name(&self, seq: u64) -> Option<String> {
        self.with(seq, |agent| agent.name.clone())
    }

    /// A number that changes whenever a child's transcript or state does.
    #[must_use]
    pub fn version(&self, seq: u64) -> Option<(u64, AgentState)> {
        self.with(seq, |agent| (agent.version, agent.state))
    }

    /// A child's transcript as it stands, with a closing line once it ended.
    #[must_use]
    pub fn transcript(&self, seq: u64) -> Vec<Entry> {
        let now = Instant::now();
        self.with(seq, |agent| {
            let mut entries = vec![Entry::user(agent.task.clone())];
            entries.extend(agent.entries.iter().cloned());
            if !agent.state.is_live() {
                entries.push(Entry::notice(agent.row(now).ended_notice()));
            }
            entries
        })
        .unwrap_or_default()
    }

    /// Asks a working child to stop; returns false when it already ended.
    pub fn stop(&self, seq: u64) -> bool {
        self.with(seq, |agent| {
            let live = agent.state.is_live();
            if live {
                agent.cancellation.cancel();
            }
            live
        })
        .unwrap_or(false)
    }

    /// Queues one message for a working child, read at its next boundary.
    pub fn steer(&self, seq: u64, text: &str) -> Result<()> {
        let steering = self
            .with(seq, |agent| {
                agent.state.is_live().then(|| Arc::clone(&agent.steering))
            })
            .flatten()
            .ok_or_else(|| {
                RuneError::new(ErrorCode::InvalidState, "the agent is no longer running")
            })?;
        steering.submit(text.trim())
    }

    /// Forgets every child that ended, as a new turn starts.
    pub fn clear_finished(&self) {
        self.lock().retain(|agent| agent.state.is_live());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started(board: &Board, seq: u64, name: &str) -> Cancellation {
        let cancellation = Cancellation::new();
        board.start(
            seq,
            name,
            "find the parser\nand report",
            cancellation.clone(),
            Arc::new(SteeringQueue::new(2)),
        );
        cancellation
    }

    #[test]
    fn a_child_is_added_updated_and_finished() {
        let board = Board::default();
        assert!(board.is_empty());
        started(&board, 1, "child-1");
        started(&board, 2, "reviewer-2");
        assert_eq!(board.running(), 2);
        let rows = board.rows();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "child-1");
        assert_eq!(rows[0].task, "find the parser");
        assert_eq!(rows[0].state, AgentState::Running);

        board.tokens(1, 1_200);
        board.tokens(1, 300);
        board.set_waiting(2, true);
        let rows = board.rows();
        assert_eq!(rows[0].tokens, 1_500);
        assert_eq!(rows[1].state, AgentState::Approval);
        assert_eq!(board.running(), 2);
        board.set_waiting(2, false);
        assert_eq!(board.rows()[1].state, AgentState::Running);

        let row = board.finish(1, AgentState::Done).expect("row");
        assert_eq!(row.state, AgentState::Done);
        assert_eq!(board.running(), 1);
        // A finished child keeps its state.
        board.set_waiting(1, true);
        assert_eq!(board.rows()[0].state, AgentState::Done);
        assert!(!board.stop(1));
        assert!(board.steer(1, "more").is_err());

        board.finish(2, AgentState::Failed);
        assert_eq!(board.rows()[1].state, AgentState::Failed);
        board.clear_finished();
        assert!(board.is_empty());
    }

    #[test]
    fn deltas_extend_the_newest_entry_of_the_same_speaker() {
        let board = Board::default();
        started(&board, 1, "child-1");
        board.text(1, Speaker::Reasoning, "thinking ");
        board.text(1, Speaker::Reasoning, "hard");
        board.text(1, Speaker::Assistant, "The parser ");
        board.entry(1, Entry::tool("read_file src/lex.rs"));
        board.text(1, Speaker::Assistant, "is in lex.rs");
        let texts: Vec<String> = board
            .transcript(1)
            .into_iter()
            .map(|entry| entry.text)
            .collect();
        assert_eq!(
            texts,
            [
                "find the parser",
                "thinking hard",
                "The parser ",
                "read_file src/lex.rs",
                "is in lex.rs"
            ]
        );
        let before = board.version(1).expect("version");
        board.finish(1, AgentState::Done);
        assert_ne!(board.version(1), Some(before));
        let last = board.transcript(1).pop().expect("closing line");
        assert!(
            last.text.starts_with("subagent 1 finished ("),
            "{}",
            last.text
        );
    }

    #[test]
    fn the_transcript_keeps_the_newest_bytes_under_its_cap() {
        let board = Board::new(32);
        started(&board, 1, "child-1");
        for index in 0..10 {
            board.entry(1, Entry::tool(format!("call number {index}")));
        }
        let texts: Vec<String> = board
            .transcript(1)
            .into_iter()
            .skip(1)
            .map(|entry| entry.text)
            .collect();
        assert_eq!(texts, ["call number 8", "call number 9"]);
        // One entry longer than the cap keeps its tail, on a char boundary.
        board.text(1, Speaker::Assistant, &"\u{e9}".repeat(40));
        let texts: Vec<String> = board
            .transcript(1)
            .into_iter()
            .skip(1)
            .map(|entry| entry.text)
            .collect();
        assert_eq!(texts.len(), 1);
        assert!(texts[0].len() <= 32, "{}", texts[0].len());
        assert!(texts[0].chars().all(|ch| ch == '\u{e9}'));
    }

    #[test]
    fn stop_cancels_only_that_child_and_reads_as_stopped() {
        let board = Board::default();
        let parent = Cancellation::new();
        let first = parent.child();
        let second = parent.child();
        let queue = Arc::new(SteeringQueue::new(2));
        board.start(1, "child-1", "a", first.clone(), Arc::clone(&queue));
        board.start(
            2,
            "child-2",
            "b",
            second.clone(),
            Arc::new(SteeringQueue::new(2)),
        );
        assert!(board.stop(1));
        assert!(first.is_cancelled());
        assert!(!second.is_cancelled());
        assert!(!parent.is_cancelled());
        // Its work ends on a cancellation error; the board says stopped.
        let row = board.finish(1, AgentState::Failed).expect("row");
        assert_eq!(row.state, AgentState::Stopped);
        assert!(row.ended_notice().starts_with("subagent 1 stopped ("));
        board.steer(2, " look again ").expect("steer");
        assert!(queue.is_empty());
        assert!(board.steer(1, "late").is_err());
    }

    #[test]
    fn rows_and_notices_read_plainly() {
        let row = AgentRow {
            seq: 3,
            name: "reviewer-3".to_owned(),
            task: "review the parser for panics on empty input".to_owned(),
            state: AgentState::Running,
            elapsed: Duration::from_secs(75),
            tokens: 3_400,
            runs_on: None,
        };
        assert_eq!(
            row.text(200),
            "reviewer-3  running  1m15s  3.4k tokens  review the parser for panics on empty input"
        );
        let short = row.text(46);
        assert!(rune_term::width::str_width(&short) <= 46, "{short}");
        assert!(short.ends_with("..."), "{short}");
        assert_eq!(row.text(10), "reviewer-3  running  1m15s  3.4k tokens");
        assert_eq!(
            started_notice("child-1", "\n  find it \n then more"),
            "subagent 1 started: find it"
        );
        assert_eq!(
            AgentRow {
                state: AgentState::Failed,
                ..row.clone()
            }
            .ended_notice(),
            "subagent reviewer-3 failed (1m15s, 3.4k tokens)"
        );
        let elsewhere = AgentRow {
            runs_on: Some("small on second".to_owned()),
            ..row
        };
        assert_eq!(
            elsewhere.text(70),
            "reviewer-3  running  1m15s  3.4k tokens  small on second  review th..."
        );
        assert_eq!(
            elsewhere.ended_notice(),
            "subagent reviewer-3 finished (1m15s, 3.4k tokens, small on second)"
        );
        assert_eq!(elapsed_text(Duration::from_secs(3_725)), "1h02m");
    }
}

//! Checkpoints of a session: a snapshot at each turn boundary, the timeline
//! `/undo` and `/redo` walk, and restores.
//!
//! The snapshots themselves live in a private git directory per workspace,
//! [`Shadow`], shared with embedders through `rune-session`.

use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::channel::{self, Sender};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::{SortedMap, SortedSet};
use rune_session::event::{Boundary, RestoreDirection, SessionEvent};
pub use rune_session::shadow::{
    ChangeKind, Entry, FileChange, HeldFile, NotHeld, Outside, Shadow, Snapshot, Step, Touched,
    remove_session, store_size,
};

use crate::beside::{Beside, Missed, Of, Way};

/// Largest a workspace's checkpoint store may grow before old sessions are removed.
pub const STORE_CAP: u64 = 1_073_741_824;
/// Longest a tool call that can change files waits for the snapshot of the turn's
/// start. The first one in a large project takes several seconds.
const CHANGE_WAIT: Duration = Duration::from_secs(15);
/// How long that wait goes without a word.
const QUIET_WAIT: Duration = Duration::from_millis(700);
/// Longest a restore waits for queued snapshots.
const RESTORE_WAIT: Duration = Duration::from_secs(60);

/// One checkpoint as the session log records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckpointRecord {
    pub turn: u64,
    pub boundary: Boundary,
    pub snapshot: Snapshot,
    pub complete: bool,
    /// The command it was taken before, for one in the middle of a turn.
    pub before: Option<String>,
    /// The files somebody else changed during the turn, as far as is known.
    pub outside: Vec<String>,
    /// Whether the turn had changed them before that.
    pub mixed: bool,
    /// The files the turn changed that no checkpoint holds.
    pub unheld: Vec<String>,
}

impl CheckpointRecord {
    fn event(&self) -> SessionEvent {
        SessionEvent::WorkspaceCheckpoint {
            turn: self.turn,
            boundary: self.boundary,
            tree: self.snapshot.tree.clone(),
            commit: self.snapshot.commit.clone(),
            parent: self.snapshot.parent.clone(),
            skipped: self.snapshot.skipped.clone(),
            complete: self.complete,
            before: self.before.clone(),
            outside: self.outside.clone(),
            mixed: self.mixed,
            unheld: self.unheld.clone(),
        }
    }
}

/// Shows a line in the transcript of the session that owns the checkpoints.
pub type Notify = Arc<dyn Fn(String) + Send + Sync>;

/// Appends a checkpoint event to the session log.
pub type Record = Arc<dyn Fn(SessionEvent) -> Result<()> + Send + Sync>;

/// The tree a turn started from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnStart {
    pub tree: String,
    /// False when the snapshot was not ready before the turn changed files.
    pub complete: bool,
}

/// A session's checkpoints and restores, in the order they happened.
#[derive(Clone, Debug, Default)]
pub struct Timeline {
    /// Tree or commit the workspace last held: the newest checkpoint or restore target.
    current: Option<String>,
    /// Every checkpoint tree with its turn, oldest first.
    trees: Vec<(u64, String)>,
    starts: SortedMap<u64, TurnStart>,
    /// Turns whose start and end trees differ, oldest first.
    changed: Vec<u64>,
    /// The tree each of those turns ended with.
    ends: SortedMap<u64, String>,
    /// The files somebody else changed while a turn ran, with its number.
    outside: Vec<(u64, Outside)>,
    /// Turns that began and were cut off, so that nothing says how they left the files.
    open: SortedSet<u64>,
    /// The turn begun last, and those with a call that can change files and no
    /// checkpoint so far.
    running: u64,
    unsaved: SortedSet<u64>,
    /// Turns with a command that may have changed files its words do not name. Of those
    /// that git ignores nothing is known then.
    unclear: SortedSet<u64>,
    undone: SortedSet<u64>,
    /// The folder the session works in, as it was recorded last.
    folder: Option<String>,
    /// What it did in the folders it was in before. Their checkpoints are in other
    /// stores, and it can come back to them.
    away: SortedMap<String, Self>,
    /// All turns begun in this folder.
    begun: SortedSet<u64>,
    /// Each step back not yet redone, oldest first.
    redo: Vec<Undone>,
    /// The commit from before the last step in either direction, which tells it from
    /// others.
    saved: Option<String>,
    /// Turns that changed files no checkpoint holds, as far as the copies of them tell.
    /// One that was cut off has nothing else to say so.
    beside: SortedSet<u64>,
}

/// One step back: the turns it took back, oldest first, the commit that holds the
/// files as they were before it, and what holds them as it left them.
#[derive(Clone, Debug)]
struct Undone {
    turns: Vec<u64>,
    saved: String,
    left: String,
}

impl Timeline {
    /// Rebuilds the timeline from a session's events.
    pub fn from_events(events: &[SessionEvent]) -> Self {
        let mut timeline = Self::default();
        for event in events {
            timeline.apply(event);
        }
        timeline
    }

    /// Takes one event into account; events of other kinds are ignored.
    pub fn apply(&mut self, event: &SessionEvent) {
        match event {
            // What was kept of the folder before is in another store, and no undo of a
            // turn there belongs here.
            SessionEvent::WorkspaceSet { workspace } => {
                let is_same = |folder: &String| {
                    // Windows and most Macs do not tell names apart by their case.
                    folder == workspace
                        || cfg!(any(windows, target_os = "macos"))
                            && folder.to_lowercase() == workspace.to_lowercase()
                };
                if let Some(before) = self.folder.take().filter(|before| !is_same(before)) {
                    let mut away = std::mem::take(&mut self.away);
                    away.insert(before, std::mem::take(self));
                    let known = away.keys().find(|folder| is_same(folder)).cloned();
                    *self = known
                        .and_then(|folder| away.remove(&folder))
                        .unwrap_or_default();
                    self.away = away;
                }
                self.folder = Some(workspace.clone());
            }
            SessionEvent::ToolCall {
                name, arguments, ..
            } => {
                let changes = match name.as_str() {
                    "write_file" | "edit_file" | "apply_patch" | "rename_file" => true,
                    "shell" => serde_json::from_str::<serde_json::Value>(arguments)
                        .ok()
                        .and_then(|arguments| {
                            let command = arguments.get("command")?.as_str()?;
                            if crate::gone::is_unclear(command) {
                                self.unclear.insert(self.running);
                            }
                            Some(!rune_policy::checks::reads_only(command))
                        })
                        .unwrap_or_default(),
                    _ => false,
                };
                if changes && self.before_turn(self.running).is_none() {
                    self.unsaved.insert(self.running);
                }
            }
            // Taken in the middle of a turn: what the turn did is still told by
            // its start and end.
            SessionEvent::WorkspaceCheckpoint {
                turn,
                tree,
                complete,
                before: Some(_),
                outside,
                mixed,
                ..
            } => {
                if !self.starts.contains_key(turn) {
                    let start = match &self.current {
                        Some(current) => TurnStart {
                            tree: current.clone(),
                            complete: true,
                        },
                        None => TurnStart {
                            tree: tree.clone(),
                            complete: *complete,
                        },
                    };
                    self.starts.insert(*turn, start);
                }
                self.note_outside(*turn, tree, outside, *mixed);
                self.trees.push((*turn, tree.clone()));
                self.current = Some(tree.clone());
            }
            SessionEvent::TurnStarted { turn } => {
                self.open.insert(*turn);
                self.begun.insert(*turn);
                self.running = *turn;
            }
            SessionEvent::TurnFinished { turn }
            | SessionEvent::TurnCancelled { turn }
            | SessionEvent::TurnFailed { turn, .. } => {
                self.open.remove(turn);
            }
            SessionEvent::WorkspaceCheckpoint {
                turn,
                boundary,
                tree,
                complete,
                outside,
                mixed,
                unheld,
                ..
            } => {
                self.note_outside(*turn, tree, outside, *mixed);
                if *boundary == Boundary::End && !complete {
                    // It could not be taken, so nothing says how the turn left the files.
                    self.open.insert(*turn);
                    self.starts.entry(*turn).or_insert_with(|| TurnStart {
                        tree: tree.clone(),
                        complete: true,
                    });
                    return;
                }
                match boundary {
                    Boundary::Start => {
                        self.starts.insert(
                            *turn,
                            TurnStart {
                                tree: tree.clone(),
                                complete: *complete,
                            },
                        );
                    }
                    Boundary::End => {
                        self.open.remove(turn);
                        // A start identical to the previous checkpoint was not
                        // recorded, so the turn started from the current tree.
                        if !self.starts.contains_key(turn)
                            && let Some(current) = &self.current
                        {
                            self.starts.insert(
                                *turn,
                                TurnStart {
                                    tree: current.clone(),
                                    complete: true,
                                },
                            );
                        }
                        let changed = self
                            .starts
                            .get(turn)
                            .is_some_and(|start| start.tree != *tree || !unheld.is_empty());
                        if changed {
                            if !self.changed.contains(turn) {
                                self.changed.push(*turn);
                            }
                            self.ends.insert(*turn, tree.clone());
                            self.undone.remove(turn);
                            self.redo.clear();
                        }
                    }
                }
                self.trees.push((*turn, tree.clone()));
                self.current = Some(tree.clone());
            }
            SessionEvent::Restored {
                turn,
                direction,
                target,
                saved,
                left,
            } => {
                self.saved = Some(saved.clone());
                let left = left.as_ref().unwrap_or(target);
                match direction {
                    RestoreDirection::Undo => {
                        let mut turns = self.close_from(*turn, saved);
                        turns.insert(0, *turn);
                        turns.dedup();
                        self.took_back(turns, saved, left);
                    }
                    RestoreDirection::Redo => {
                        self.undone.remove(turn);
                        for turn in self.redo.pop().map(|step| step.turns).unwrap_or_default() {
                            self.undone.remove(&turn);
                        }
                    }
                    // Going back to before a turn takes back every turn from it
                    // on.
                    RestoreDirection::Turn if self.starts_from(*turn, target) => {
                        self.close_from(*turn, saved);
                        let turns = self.not_undone(*turn).collect();
                        self.took_back(turns, saved, left);
                    }
                    // A checkpoint in the middle of one takes back a part, which is
                    // no step of its own here: the turn now ends there.
                    RestoreDirection::Turn => {
                        let later: Vec<u64> = self.not_undone(turn.saturating_add(1)).collect();
                        self.undone.extend(later);
                        self.undone.remove(turn);
                        self.open.retain(|open| open < turn);
                        if !self.changed.contains(turn) {
                            self.changed.push(*turn);
                            self.changed.sort_unstable();
                        }
                        self.ends.insert(*turn, target.clone());
                        let at =
                            |(of, outside): &(u64, Outside)| of == turn && outside.tree == *target;
                        if let Some(at) = self.outside.iter().position(at) {
                            self.outside.truncate(at.saturating_add(1));
                        }
                    }
                }
                self.current = Some(left.clone());
            }
            _ => {}
        }
    }

    /// Notes files somebody else changed during a turn, as `tree` has them.
    fn note_outside(&mut self, turn: u64, tree: &str, files: &[String], mixed: bool) {
        if !files.is_empty() {
            let outside = Outside {
                tree: tree.to_owned(),
                files: files.to_vec(),
                mixed,
            };
            self.outside.push((turn, outside));
        }
    }

    /// The files somebody else changed while `turn` ran, oldest first.
    fn outside_of(&self, turn: u64) -> impl Iterator<Item = &Outside> {
        let of_turn = move |(of, outside)| (of == turn).then_some(outside);
        self.outside
            .iter()
            .filter_map(move |(of, outside)| of_turn((*of, outside)))
    }

    /// Takes the turns from `turn` on that were cut off as ended, and returns them:
    /// each with the files as the next turn found them or, after the last, as they were
    /// `saved` before a step back.
    fn close_from(&mut self, turn: u64, saved: &str) -> Vec<u64> {
        let cut: Vec<u64> = self
            .open
            .iter()
            .copied()
            .filter(|open| *open >= turn)
            .collect();
        self.open.retain(|open| *open < turn);
        let mut closed = Vec::new();
        for turn in cut {
            let Some(start) = self.before_turn(turn) else {
                continue;
            };
            let next = self.starts.iter().find(|(of, _)| **of > turn);
            let end = next
                .map_or(saved, |(_, next)| next.tree.as_str())
                .to_owned();
            if end == start.tree && !self.beside.contains(&turn) {
                continue;
            }
            self.starts.insert(turn, start);
            self.ends.insert(turn, end);
            if !self.changed.contains(&turn) {
                self.changed.push(turn);
                self.changed.sort_unstable();
            }
            closed.push(turn);
        }
        closed
    }

    /// Notes a step back over `turns`, if there were any.
    fn took_back(&mut self, turns: Vec<u64>, saved: &str, left: &str) {
        if !turns.is_empty() {
            self.undone.extend(turns.iter().copied());
            self.redo.push(Undone {
                turns,
                saved: saved.to_owned(),
                left: left.to_owned(),
            });
        }
    }

    /// The turns from `turn` on that changed files and are not undone, oldest first.
    fn not_undone(&self, turn: u64) -> impl Iterator<Item = u64> {
        self.changed
            .iter()
            .copied()
            .filter(move |changed| *changed >= turn && !self.undone.contains(changed))
    }

    /// Whether `tree` is what `turn` started from.
    fn starts_from(&self, turn: u64, tree: &str) -> bool {
        self.before_turn(turn)
            .is_some_and(|start| start.tree == tree)
    }

    /// What has to be taken back for a restore, or brought back, newest first.
    ///
    /// Each step is what one turn changed. What changed between two turns is the
    /// user's and in none of them.
    fn steps(&self, request: &RestoreRequest) -> Vec<Step> {
        let turn = request.turn;
        let step = |from: Option<String>, to: &str, unsure: bool| Step {
            from,
            to: to.to_owned(),
            outside: Vec::new(),
            unsure,
        };
        if request.direction == RestoreDirection::Redo {
            let undone = self.redo.last();
            let from = undone.map(|undone| undone.left.clone());
            return vec![step(from, &request.target, false)];
        }
        let part = request.by_id && !self.starts_from(turn, &request.target);
        let first = if part { turn.saturating_add(1) } else { turn };
        let mut turns: SortedSet<u64> = self.not_undone(first).collect();
        turns.extend(self.open.iter().copied().filter(|open| *open >= first));
        turns.extend(self.late().into_iter().filter(|late| *late > turn));
        let mut steps = Vec::new();
        // How a turn left the files, or, of one that was cut off, what is next known
        // of them, which has what the user did as well.
        let left_by = |turn: u64| {
            if self.open.contains(&turn) {
                let later = self.starts.iter().find(|(of, _)| **of > turn);
                (later.map(|(_, start)| start.tree.clone()), true)
            } else {
                let start = || self.before_turn(turn).map(|start| start.tree);
                (self.ends.get(&turn).cloned().or_else(start), false)
            }
        };
        for turn in turns.into_iter().rev() {
            let Some(start) = self.before_turn(turn) else {
                continue;
            };
            let (from, unsure) = left_by(turn);
            let all = |outside: &Outside| outside.files.iter().any(|file| file == ALL);
            let unsure = unsure || self.outside_of(turn).any(all);
            steps.push(Step {
                outside: self.outside_of(turn).cloned().collect(),
                ..step(from, &start.tree, unsure)
            });
            let earlier = self.trees.iter().rev().find(|(of, _)| *of < turn);
            if !start.complete
                && let Some((_, tree)) = earlier
            {
                steps.push(step(Some(start.tree), tree, true));
            }
        }
        if part {
            let (from, unsure) = if self.undone.contains(&turn) {
                (self.before_turn(turn).map(|start| start.tree), false)
            } else {
                left_by(turn)
            };
            let outside = self.outside_of(turn);
            let later = outside
                .skip_while(|outside| outside.tree != request.target)
                .skip(1);
            steps.push(Step {
                outside: later.cloned().collect(),
                ..step(from, &request.target, unsure)
            });
        }
        steps
    }

    /// The turns whose files that no checkpoint holds go with this request: those a step
    /// forward brings back, or those a step back takes away, oldest first.
    fn beside_steps(&self, request: &RestoreRequest) -> Vec<u64> {
        if request.direction == RestoreDirection::Redo {
            return self
                .redo
                .last()
                .map(|step| step.turns.clone())
                .unwrap_or_default();
        }
        let part = request.by_id && !self.starts_from(request.turn, &request.target);
        let first = request.turn.saturating_add(u64::from(part));
        let turns = self.beside.iter().copied();
        turns
            .filter(|turn| *turn >= first && !self.undone.contains(turn))
            .collect()
    }

    /// Whether one of the turns of this request may have changed files nobody knows of.
    fn is_unclear(&self, request: &RestoreRequest) -> bool {
        let of_step = request.rest || request.direction == RestoreDirection::Redo;
        let redone = self.redo.last().filter(|_| of_step);
        redone.map_or_else(
            || {
                let mut turns = self.unclear.iter();
                turns.any(|turn| *turn >= request.turn && !self.undone.contains(turn))
            },
            |step| step.turns.iter().any(|turn| self.unclear.contains(turn)),
        )
    }

    /// What to say when no turn is left to take back.
    fn nothing_left(&self) -> String {
        let known = if self.changed.is_empty() {
            "no turn in this session changed files"
        } else {
            "each turn that changed files is taken back"
        };
        if self.unclear.is_empty() {
            return format!("nothing to undo: {known}");
        }
        format!(
            "nothing to undo that Rune knows of: {known}, but a command may have changed files \
             that git ignores"
        )
    }

    /// Notes which turns have copies of files that no checkpoint holds.
    fn know_beside(&mut self, beside: &mut Beside) {
        beside.leave_out(|turn| self.away.values().any(|away| away.begun.contains(&turn)));
        self.beside = beside.turns().collect();
    }

    /// The folder the session was in before with the last turn that changed files there
    /// and is not taken back.
    fn left_behind(&self) -> Option<(String, u64)> {
        let changed = |(folder, away): (&String, &Self)| {
            let turn = away.not_undone(0).last()?;
            Some((folder.clone(), turn))
        };
        let changed = self.away.iter().filter_map(changed);
        changed.max_by_key(|(_, turn)| *turn)
    }

    /// The tree `turn` is known to have started from, while it runs and after.
    fn start_of(&self, turn: u64) -> Option<String> {
        match self.starts.get(&turn) {
            Some(start) => start.complete.then(|| start.tree.clone()),
            // It repeated the last one, so it was not recorded.
            None => self.current.clone(),
        }
    }

    /// Whether `turn` changed files.
    pub fn changed_files(&self, turn: u64) -> bool {
        self.changed.contains(&turn)
    }

    /// Turn and start tree of the newest turn that changed files and is not undone. When
    /// there is none, of the newest that was cut off, which may have changed some.
    pub fn undo_target(&self) -> Option<(u64, String)> {
        let changed = self
            .changed
            .iter()
            .rev()
            .find(|turn| !self.undone.contains(turn))
            .and_then(|turn| Some((*turn, self.starts.get(turn)?.tree.clone())));
        changed.or_else(|| {
            let turn = *self.open.iter().next_back()?;
            let start = self.before_turn(turn).filter(|start| start.complete)?;
            Some((turn, start.tree))
        })
    }

    /// Last turn and saved commit of the newest step back not yet redone.
    pub fn redo_target(&self) -> Option<(u64, String)> {
        let step = self.redo.last()?;
        Some((*step.turns.last()?, step.saved.clone()))
    }

    /// The tree the workspace held before `turn`: its start checkpoint, or the
    /// newest checkpoint of an earlier turn when the turn recorded none.
    pub fn before_turn(&self, turn: u64) -> Option<TurnStart> {
        if let Some(start) = self.starts.get(&turn) {
            return Some(start.clone());
        }
        self.trees
            .iter()
            .rev()
            .find(|(recorded, _)| *recorded < turn)
            .map(|(_, tree)| TurnStart {
                tree: tree.clone(),
                complete: true,
            })
    }

    /// The trees before and after each turn that changed files and is not
    /// undone, oldest first. What changed between two turns is the user's.
    pub fn spans(&self) -> Vec<(String, String)> {
        self.changed
            .iter()
            .filter(|turn| !self.undone.contains(turn))
            .filter_map(|turn| {
                let start = self.starts.get(turn)?;
                Some((start.tree.clone(), self.ends.get(turn)?.clone()))
            })
            .collect()
    }

    /// The turns not undone whose first snapshot came after they had begun to
    /// change files, and those that have none: Rune was killed before it was there, or a
    /// run took no checkpoints.
    pub fn late(&self) -> Vec<u64> {
        let late = self
            .starts
            .iter()
            .filter(|(turn, start)| !start.complete && !self.undone.contains(turn))
            .map(|(turn, _)| *turn);
        let never = self.unsaved.iter().copied();
        let never = never.filter(|turn| !self.starts.contains_key(turn));
        let mut turns: SortedSet<u64> = late.collect();
        turns.extend(never);
        turns.into_iter().collect()
    }

    /// The tree or commit the workspace was last known to hold.
    pub fn current(&self) -> Option<&str> {
        self.current.as_deref()
    }
}

/// A restore asked for: the turn it refers to, what to restore to, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoreRequest {
    pub turn: u64,
    pub target: String,
    pub direction: RestoreDirection,
    /// Set when `target` is a checkpoint asked for by its id and not the state
    /// before the turn, which may be the one thing that is not known.
    pub by_id: bool,
    /// Set to do what an earlier try left, and no more.
    pub rest: bool,
}

/// What a restore did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestoreReport {
    /// The files restored, listed as the turn changed them: an undo of a turn
    /// that created a file lists it as added. A redo lists what it puts back.
    Done(Restored),
    /// Files to restore that somebody else changed as well; nothing was written.
    OutsideChanges(Vec<FileChange>),
}

/// The files of a restore: those it was about, and those among them that stay as they are.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Restored {
    pub changes: Vec<FileChange>,
    /// Files no checkpoint holds, and of which no copy was kept.
    pub missed: Vec<Missed>,
    /// Whether a command may have changed files that nobody knows of.
    pub unclear: bool,
}

impl Restored {
    /// Whether there was nothing to put back.
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty() && self.missed.is_empty()
    }

    /// The files that stay as they are.
    fn left(&self) -> Vec<&str> {
        let kept = self.changes.iter().filter(|change| stays(change));
        let kept = kept.map(|change| change.path.as_str());
        kept.chain(self.missed.iter().map(|missed| missed.path.as_str()))
            .collect()
    }

    /// Says what was put back `to` a place, such as "before turn 3". That is the
    /// workspace only when nothing had to be left out.
    pub fn heading(&self, to: &str) -> String {
        let left = self.left().len();
        if left == 0 && self.unclear {
            return format!("restored all Rune knows of to {to}");
        }
        if left == 0 {
            return format!("restored the workspace to {to}");
        }
        let all = self.changes.len().saturating_add(self.missed.len());
        let files = if all == 1 { "file" } else { "files" };
        format!(
            "restored {} of {all} {files} to {to}",
            all.saturating_sub(left)
        )
    }

    /// One line for each file, those that stay last.
    pub fn lines(&self, redo: bool, done: bool) -> Vec<String> {
        /// Most files listed that went back, and most that did not.
        const LISTED: usize = 40;
        let line = |change: &FileChange| {
            if redo {
                change.line()
            } else {
                change.undo_line(done)
            }
        };
        let (left, back): (Vec<_>, Vec<_>) = self.changes.iter().partition(|change| stays(change));
        let more = back.len().saturating_sub(LISTED);
        let more = (more > 0).then(|| format!("and {more} more files"));
        let missed = self.missed.iter().map(|missed| missed.line(done));
        let others = self.missed.len().saturating_sub(LISTED);
        let others = (others > 0).then(|| format!("and {others} more that stay as they are"));
        let unclear = self.unclear.then(|| {
            "a command may have changed files that git ignores; those are not looked at".to_owned()
        });
        back.into_iter()
            .take(LISTED)
            .map(line)
            .chain(more)
            .chain(left.into_iter().map(line))
            .chain(missed.take(LISTED))
            .chain(others)
            .chain(unclear)
            .collect()
    }

    /// The same for the model, which would otherwise go on from files that are not there.
    pub fn told(&self, to: &str) -> String {
        /// Most files named.
        const NAMED: usize = 20;
        let left = self.left();
        let unclear = if self.unclear {
            " What a command did to files that git ignores is not known and still stands."
        } else {
            ""
        };
        if left.is_empty() {
            return format!("Files were restored to their state {to}.{unclear}");
        }
        let mut names: Vec<String> = left
            .iter()
            .take(NAMED)
            .map(|path| format!("`{path}`"))
            .collect();
        if left.len() > NAMED {
            names.push(format!("{} more", left.len().saturating_sub(NAMED)));
        }
        format!(
            "Files were restored to their state {to}, but not all of them. Not restored, and \
             still as they were: {}. Read them before you rely on what they hold.{unclear}",
            names.join(", ")
        )
    }
}

/// Says at the end of a turn what of it undo will not bring back.
pub fn not_covered(missed: &[Missed]) -> Option<String> {
    /// Most files named.
    const NAMED: usize = 3;
    let mut names: Vec<String> = missed
        .iter()
        .take(NAMED)
        .map(|missed| format!("{} ({})", missed.path, missed.why))
        .collect();
    if missed.len() > NAMED {
        names.push(format!("{} more", missed.len().saturating_sub(NAMED)));
    }
    (!names.is_empty()).then(|| format!("undo does not cover {}", names.join(", ")))
}

/// Whether a restore leaves a change of the turn as it is. One that git ignores there is
/// left too, but the turn changed the rules and not the file, or it is among the missed.
const fn stays(change: &FileChange) -> bool {
    matches!(change.kind, ChangeKind::Repository | ChangeKind::Link)
}

/// The refusal for a turn whose start snapshot was not ready in time.
pub fn incomplete(turn: u64) -> RuneError {
    RuneError::new(
        ErrorCode::InvalidState,
        format!(
            "what turn {turn} changed cannot be taken back: its checkpoint was not ready before it could change files"
        ),
    )
    .with_hint("the turns after it can be undone; `git diff` shows what is changed now")
}

/// The refusal for a turn that changed files and has no checkpoint.
fn never_saved(turn: u64) -> RuneError {
    RuneError::new(
        ErrorCode::InvalidState,
        format!("what turn {turn} changed cannot be taken back: no checkpoint is from before it"),
    )
    .with_hint("`git diff` shows what is changed now; `rune ask` takes them with --checkpoints")
}

/// What a restore works with.
pub struct Stores<'a> {
    pub shadow: &'a Shadow,
    pub session: &'a str,
    /// What was kept of the files the shadow does not hold.
    pub beside: &'a mut Beside,
    pub record: &'a Record,
}

/// Restores the workspace for one request, the procedure every entry point shares.
///
/// Only what the session changed goes back. Takes a snapshot first, so the state
/// being replaced can be brought back, and refuses without `force` when one of
/// those files was changed by somebody else too. A dry run returns the changes and
/// writes nothing.
pub fn restore_to(
    stores: Stores<'_>,
    timeline: &mut Timeline,
    request: &RestoreRequest,
    force: bool,
    dry_run: bool,
) -> Result<RestoreReport> {
    let Stores {
        shadow,
        session,
        beside,
        record,
    } = stores;
    if request.direction != RestoreDirection::Redo
        && !request.by_id
        && timeline
            .before_turn(request.turn)
            .is_some_and(|start| !start.complete)
    {
        return Err(incomplete(request.turn));
    }
    timeline.know_beside(beside);
    let (before, skipped) = shadow.stage()?;
    let way = if request.direction == RestoreDirection::Redo {
        Way::Forward
    } else {
        Way::Back
    };
    let half = shadow.cut_off_restore(session).as_ref().and_then(halfway);
    let half = half.filter(|(of, _)| *of == way).map(|(_, step)| step);
    let undone = |turn| timeline.undone.contains(&turn);
    let left_over = match way {
        Way::Back => beside.stuck(undone),
        Way::Forward => beside.waiting(undone),
    };
    let (mut steps, mut turns) = (Vec::new(), left_over);
    if request.rest {
        steps.extend(half);
    } else if way == Way::Back {
        steps.extend(half.into_iter().chain(timeline.steps(request)));
    } else {
        steps = timeline.steps(request);
        turns.clear();
    }
    let mut back = shadow.step_back(&before, &steps)?;
    if !request.rest {
        turns.extend(timeline.beside_steps(request).into_iter().map(Of::all));
        rune_core::sort::by_key(&mut turns, |of| of.turn);
    }
    // What a link led to is where it was. Its files are not put in the place of the link.
    let mut stay = beside.links(&turns);
    if request.rest {
        // What was changed since the try has found its owner.
        stay.extend(back.both.drain(..).map(|change| change.path));
    }
    back.tree = shadow.leaving(&back.tree, &before, &stay)?;
    if !force {
        // Nothing of another repository is written, so nothing there can be lost.
        back.both
            .retain(|change| change.kind != ChangeKind::Repository);
        // After a crash nothing says yet which of the two has a file.
        for change in beside.changed_since(&turns, way) {
            if !back.both.iter().any(|both| both.path == change.path) {
                back.both.push(change);
            }
        }
        if !back.both.is_empty() {
            return Ok(RestoreReport::OutsideChanges(back.both));
        }
    }
    // Going back lists the turn's own changes; going forward lists what returns.
    let as_turn = |changes: Vec<FileChange>| -> Vec<FileChange> {
        if request.direction == RestoreDirection::Redo {
            changes
        } else {
            changes.iter().map(FileChange::reversed).collect()
        }
    };
    let part = way == Way::Back && !request.rest && !turns.contains(&Of::all(request.turn));
    let unclear = timeline.is_unclear(request);
    let finish = |changes: Vec<FileChange>, beside: &mut Beside| {
        let moved = beside.restore(&turns, way, dry_run);
        let mut missed = moved.missed;
        if part {
            missed.extend(beside.of_the_middle(request.turn));
        }
        let mut changes = as_turn(changes);
        changes.retain(|change| {
            let known = || {
                let moved = moved.changes.iter().map(|change| &change.path);
                moved
                    .chain(missed.iter().map(|missed| &missed.path))
                    .any(|path| *path == change.path)
            };
            change.kind != ChangeKind::Kept || !known()
        });
        changes.extend(as_turn(moved.changes));
        RestoreReport::Done(Restored {
            changes,
            missed,
            unclear,
        })
    };
    if dry_run {
        let changes = shadow.restoring(&before, &back.tree)?;
        return Ok(finish(changes, beside));
    }
    if request.rest {
        // The log has it already.
        let changes = shadow.restore(&before, &back.tree)?;
        shadow.end_restore(session);
        return Ok(finish(changes, beside));
    }
    let saved = shadow.commit(session, "before restore", before.clone(), skipped)?;
    let left = if shadow.tree_of(&request.target)? == back.tree {
        None
    } else {
        let left = shadow.commit(session, "after restore", back.tree.clone(), Vec::new())?;
        Some(left.commit)
    };
    let event = SessionEvent::Restored {
        turn: request.turn,
        direction: request.direction,
        target: request.target.clone(),
        saved: saved.commit,
        left,
    };
    // Whoever is killed in the middle still finds the way back.
    shadow.begin_restore(session, &event)?;
    let changes = match shadow.restore(&before, &back.tree) {
        Ok(changes) => changes,
        Err(error) => {
            // Where some files could not even be put back, the note stays with them.
            if error.detail().invariant.as_deref() != Some(Shadow::HALF) {
                shadow.end_restore(session);
            }
            return Err(error);
        }
    };
    let report = finish(changes, beside);
    // Should the disk be full, the note tells the next try what was done.
    record(event.clone())?;
    shadow.end_restore(session);
    timeline.apply(&event);
    Ok(report)
}

/// What a restore that was cut off has left to do, and which way.
fn halfway(event: &SessionEvent) -> Option<(Way, Step)> {
    let SessionEvent::Restored {
        direction,
        target,
        saved,
        left,
        ..
    } = event
    else {
        return None;
    };
    let way = if *direction == RestoreDirection::Redo {
        Way::Forward
    } else {
        Way::Back
    };
    let step = Step {
        from: Some(saved.clone()),
        to: left.as_ref().unwrap_or(target).clone(),
        outside: Vec::new(),
        unsure: false,
    };
    Some((way, step))
}

/// Writes a step that was cut off into the log, as if it were done: what it had saved
/// before is what the way back then goes to. The note of it stays until the rest is done.
/// Returns what the user is told, if there was one.
pub fn take_up_cut_off(
    store: &Utf8Path,
    session: &str,
    timeline: &mut Timeline,
    beside: &mut Beside,
    record: &Record,
) -> Result<Option<&'static str>> {
    let Some(event) = Shadow::noted(store, session) else {
        return Ok(None);
    };
    let SessionEvent::Restored {
        saved, direction, ..
    } = &event
    else {
        return Ok(None);
    };
    if timeline.saved.as_ref() != Some(saved) {
        timeline.apply(&event);
        if *direction != RestoreDirection::Redo
            && let Some(step) = timeline.redo.last()
        {
            beside.stick(&step.turns);
        }
        record(event.clone())?;
    }
    Ok(Some(if *direction == RestoreDirection::Redo {
        "the last step forward was cut off, so some files are still as before it; /redo does the \
         rest"
    } else {
        "the last step back was cut off, so some files did not go back; /undo does the rest, and \
         /redo brings all of them to where they were before it"
    }))
}

/// Which restore a command asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestoreAsk {
    Undo,
    UndoConfirm,
    Redo,
    RedoConfirm,
}

/// Undoes or redoes through a session's checkpoints, or previews an undo.
///
/// Returns what to show the user, and what to tell the model when files changed.
pub fn undo_or_redo(
    checkpoints: &Checkpoints,
    ask: RestoreAsk,
    dry_run: bool,
) -> (Vec<String>, Option<String>) {
    let redo = matches!(ask, RestoreAsk::Redo | RestoreAsk::RedoConfirm);
    let mut confirmed = matches!(ask, RestoreAsk::UndoConfirm | RestoreAsk::RedoConfirm);
    let said = |request: &RestoreRequest, restored: &Restored| {
        let side = if redo { "after" } else { "before" };
        let to = format!("{side} turn {}", request.turn);
        let heading = if dry_run {
            format!("undo preview: going back to {to} would")
        } else {
            restored.heading(&to)
        };
        let lines = std::iter::once(heading).chain(restored.lines(redo, !dry_run));
        (lines.collect::<Vec<_>>(), restored.told(&to))
    };
    match checkpoints.do_the_rest(redo, dry_run) {
        Ok(None) => {}
        Ok(Some((request, restored, cut_off))) => {
            let (mut lines, told) = said(&request, &restored);
            if cut_off || !restored.changes.is_empty() {
                return (lines, (!dry_run).then_some(told));
            }
            if !confirmed {
                let command = if redo { "/redo" } else { "/undo" };
                lines.push(format!(
                    "{command} tries again; {command} confirm goes on without it"
                ));
                return (lines, None);
            }
            // That was what it was for.
            confirmed = false;
        }
        Err(error) => return (error_lines(&error), None),
    }
    let mut update = None;
    let outcome = checkpoints.restore(
        &mut |timeline| {
            let found = if redo {
                timeline.redo_target()
            } else {
                timeline.undo_target()
            };
            // What such a turn changed is not known, so neither is that it is nothing.
            if found.is_none()
                && !redo
                && let Some(turn) = timeline.late().last()
            {
                return Err(if timeline.starts.contains_key(turn) {
                    incomplete(*turn)
                } else {
                    never_saved(*turn)
                });
            }
            Ok(found.map(|(turn, target)| RestoreRequest {
                turn,
                target,
                direction: if redo {
                    RestoreDirection::Redo
                } else {
                    RestoreDirection::Undo
                },
                by_id: false,
                rest: false,
            }))
        },
        confirmed,
        dry_run,
    );
    let lines = match outcome {
        Ok(None) if redo => vec!["nothing to redo".to_owned()],
        Ok(None) if let Some(turn) = checkpoints.unsaved() => error_lines(&never_saved(turn)),
        Ok(None) => std::iter::once(match checkpoints.timeline().left_behind() {
            Some((folder, turn)) => format!(
                "nothing to undo here: turn {turn} was in {}, and its checkpoints are kept for \
                 that folder",
                rune_core::paths::display_path(&folder)
            ),
            None => checkpoints.timeline().nothing_left(),
        })
        .chain(
            checkpoints
                .still_missed()
                .iter()
                .map(|missed| missed.line(true)),
        )
        .collect(),
        Ok(Some((_, RestoreReport::OutsideChanges(changes)))) => {
            outside_change_lines(&changes, redo)
        }
        Ok(Some((request, RestoreReport::Done(restored)))) => {
            let (mut lines, told) = said(&request, &restored);
            if !dry_run {
                update = Some(told);
                if !redo && !restored.missed.is_empty() && checkpoints.has_rest() {
                    lines.push("/undo again does the rest once that is solved".to_owned());
                }
            }
            lines
        }
        Err(err) => error_lines(&err),
    };
    (lines, update)
}

/// What precedes the files a restore would replace although somebody else changed
/// them too.
pub const OUTSIDE_CHANGES: &str = "these files changed outside this session as well as in it:";

/// The lines shown when files to restore changed outside the session too, with the
/// command that goes ahead with the undo or the `redo` all the same.
pub fn outside_change_lines(changes: &[FileChange], redo: bool) -> Vec<String> {
    let mut lines = vec![OUTSIDE_CHANGES.to_owned()];
    lines.extend(changes.iter().map(FileChange::line));
    lines.push(
        if redo {
            "run /redo confirm to go ahead anyway, which replaces these changes"
        } else {
            "run /undo confirm to restore anyway (a snapshot of the current state is kept, so /redo brings it back)"
        }
        .to_owned(),
    );
    lines
}

/// What can follow the two commands.
pub const fn usage(redo: bool) -> &'static str {
    if redo {
        "usage: /redo [confirm]"
    } else {
        "usage: /undo [preview|confirm]"
    }
}

/// An error and its hint, one line each.
pub fn error_lines(err: &RuneError) -> Vec<String> {
    let mut lines = vec![err.to_string()];
    if let Some(hint) = err.hint() {
        lines.push(format!("hint: {hint}"));
    }
    lines
}

/// Starts the checkpoints of a session in a workspace, or says with `true` that
/// there is no repository to take them in.
pub fn open(
    paths: &rune_core::paths::Paths,
    workspace: &Utf8Path,
    session: &str,
    record: Record,
    notify: Notify,
) -> (Option<Checkpoints>, bool) {
    match Shadow::open(paths, workspace) {
        Ok(Some(shadow)) => (
            Some(Checkpoints::start(
                shadow,
                session.to_owned(),
                record,
                notify,
            )),
            false,
        ),
        Ok(None) => (None, true),
        Err(error) => {
            notify(format!("checkpoint failed: {}", error.message()));
            (None, false)
        }
    }
}

/// One snapshot the worker is asked to take.
struct Job {
    turn: u64,
    boundary: Boundary,
    /// At the end of a turn, when it began and who changed files during it, where its
    /// calls tell.
    own: Option<(SystemTime, Own)>,
}

/// What is known of who changed files during a turn. They are named relative to the
/// workspace, or absolute for one elsewhere, in lower case.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Own {
    /// Those its file tools changed.
    files: SortedSet<String>,
    /// Those somebody else changed after that.
    mixed: SortedSet<String>,
    /// When its commands ran, and what was found changed after them, each as it is
    /// spelled.
    ran: Vec<(SystemTime, SystemTime)>,
    changed: SortedMap<String, String>,
    /// Whether something else ran that can change any file.
    unseen: bool,
}

/// Whose work a file is that changed during a turn.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Whose {
    Turn,
    Others,
    /// Of both, or nobody can tell.
    Both,
}

impl Own {
    /// Whose work `file` is, one that is not at the end of the turn as it was when the
    /// turn `began`. `elsewhere` has what another session changed since, and `named` says
    /// that the words of a command have the file.
    ///
    /// A command can change any file, so what changed while one ran is taken for its
    /// work. What a file says it changed at another time was somebody else.
    fn whose(
        &self,
        workspace: &Utf8Path,
        file: &str,
        began: SystemTime,
        elsewhere: &SortedSet<String>,
        named: bool,
    ) -> Whose {
        let name = file.to_lowercase();
        if self.mixed.contains(&name) {
            return Whose::Both;
        }
        if elsewhere.contains(&name) {
            return if self.files.contains(&name) {
                Whose::Both
            } else {
                Whose::Others
            };
        }
        if self.unseen || self.files.contains(&name) {
            return Whose::Turn;
        }
        if self.ran.is_empty() {
            return Whose::Others;
        }
        // One that is gone does not say when it went.
        let Some(time) = last_change(&workspace.join(file)) else {
            return Whose::Turn;
        };
        let found = named || self.changed.contains_key(&name);
        // One that is moved can keep its time.
        if time < began {
            return if found { Whose::Turn } else { Whose::Both };
        }
        // Some file systems keep whole or even seconds alone, and round them down.
        let whole = time
            .duration_since(SystemTime::UNIX_EPOCH)
            .is_ok_and(|since| since.subsec_nanos() == 0);
        let step = if whole {
            Duration::from_secs(2)
        } else {
            rune_tools::changes::FILE_CLOCK_STEP
        };
        let meanwhile = |(from, until): &(SystemTime, SystemTime)| {
            time.checked_add(step).is_none_or(|time| time >= *from) && time <= *until
        };
        match self.ran.iter().any(meanwhile) {
            true => Whose::Turn,
            false if found => Whose::Both,
            false => Whose::Others,
        }
    }
}

/// The file in a store that tells the sessions of one folder what the others change.
const CHANGED: &str = "rune-changed";

/// Milliseconds since 1970, by which that file tells the time.
fn milliseconds(time: SystemTime) -> u64 {
    let since = time.duration_since(SystemTime::UNIX_EPOCH);
    since.map_or(0, |since| since.as_millis().try_into().unwrap_or(u64::MAX))
}

/// Tells other sessions that `session` is about to change `files`. That is a line for
/// each call of a file tool, so a failure only leaves out what they would be told.
fn tell_others(store: &Utf8Path, session: &str, files: &[String]) {
    /// Largest it may grow. What is older than a turn that runs is of no use.
    const LARGEST: u64 = 1024 * 1024;
    let path = store.join(CHANGED);
    let line = serde_json::json!([milliseconds(SystemTime::now()), session, files]);
    if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > LARGEST) {
        let _ = std::fs::remove_file(&path);
    }
    let _ = rune_core::paths::append_private(
        &path,
        &format!(
            "{line}
"
        ),
    );
}

/// The files other sessions changed in the folder since then, in lower case.
fn told_by_others(store: &Utf8Path, session: &str, since: SystemTime) -> SortedSet<String> {
    let told = std::fs::read_to_string(store.join(CHANGED)).unwrap_or_default();
    let since = milliseconds(since);
    let mut files = SortedSet::new();
    for line in told.lines() {
        let Ok(line) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if line[0].as_u64() >= Some(since) && line[1] != session {
            let named = line[2].as_array().into_iter().flatten();
            files.extend(named.filter_map(|file| Some(file.as_str()?.to_lowercase())));
        }
    }
    files
}

/// When a file, or what it is called, changed last, as far as it says.
fn last_change(path: &Utf8Path) -> Option<SystemTime> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    #[cfg(unix)]
    let arrived = {
        use std::os::unix::fs::MetadataExt as _;
        let since = Duration::new(
            u64::try_from(meta.ctime()).unwrap_or_default(),
            u32::try_from(meta.ctime_nsec()).unwrap_or_default(),
        );
        SystemTime::UNIX_EPOCH.checked_add(since)
    };
    #[cfg(not(unix))]
    let arrived = meta.created().ok();
    Some(arrived.map_or(modified, |arrived| arrived.max(modified)))
}

/// Most files told apart as somebody else's at the end of a turn. More of them come
/// from another branch or an unpacked archive, and belong to a large project.
const MOST_OUTSIDE: usize = 1_000;
/// Stands for all files of a turn, where nobody can tell which of them are its own.
const ALL: &str = "*";

/// The files a call can change.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Change {
    /// Those it names, relative to the workspace, or absolute for one elsewhere.
    pub files: Vec<String>,
    /// Whether it can change any other as well.
    pub any: bool,
    /// How the call and the turn call these files, with the name each has. A link on the
    /// way can be gone when the turn has ended.
    names: Vec<(String, String)>,
    /// The command line it runs and the directory it starts in, whose words say more.
    line: Option<(String, Option<String>)>,
}

impl Change {
    /// A change of these files and no other.
    pub const fn of(files: Vec<String>) -> Self {
        Self {
            files,
            any: false,
            names: Vec::new(),
            line: None,
        }
    }

    /// A change of any file, by this command line where it is one.
    fn unknown(line: Option<(String, Option<String>)>) -> Self {
        Self {
            any: true,
            line,
            ..Self::of(Vec::new())
        }
    }
}

/// The files a call can change. Any for a command, for a tool of a server, and for a file
/// tool with `hooks` after it.
pub fn changes_of(
    context: &rune_tools::contract::ExecutionContext,
    hooks: &[rune_core::config::Hook],
    name: &str,
    arguments: &serde_json::Value,
) -> Change {
    let text = |key: &str| arguments.get(key).and_then(serde_json::Value::as_str);
    match name {
        "write_file" | "edit_file" | "apply_patch" | "rename_file" => {}
        "create_directory" => return Change::default(),
        "shell" => {
            let command = text("command").unwrap_or_default();
            if !command.is_empty() && rune_policy::checks::reads_only(command) {
                return Change::default();
            }
            let directory = text("cwd").map(str::to_owned);
            return Change::unknown(Some((command.to_owned(), directory)));
        }
        _ => return Change::unknown(None),
    }
    let workspace = spelled(context.workspace());
    let mut names = Vec::new();
    let mut files = Vec::new();
    for raw in rune_agent::verify::paths_in(name, arguments) {
        // One that cannot be resolved is refused.
        let Some(file) = named_file(context, &workspace, &raw) else {
            continue;
        };
        if let Ok(resolved) = rune_tools::resolve(context, &raw) {
            names.push((plain(resolved.path.as_str()), file.clone()));
        }
        names.push((plain(&raw), file.clone()));
        files.push(file);
    }
    Change {
        any: !hooks.is_empty(),
        names,
        ..Change::of(files)
    }
}

/// A path as it is spelled on disk, which is how a snapshot has it. What is not there
/// keeps its name in the folder it was in.
pub fn spelled(path: &Utf8Path) -> Utf8PathBuf {
    if let Ok(real) = path.canonicalize_utf8() {
        return real;
    }
    match (path.parent(), path.file_name()) {
        (Some(folder), Some(name)) if !folder.as_str().is_empty() => spelled(folder).join(name),
        _ => path.to_owned(),
    }
}

/// A file a call names, relative to the workspace: `None` when it cannot be placed, and
/// nothing when it is outside. `workspace` is [`spelled`].
fn in_project(
    context: &rune_tools::contract::ExecutionContext,
    workspace: &Utf8Path,
    raw: &str,
) -> Option<String> {
    let named = rune_tools::resolve(context, raw).ok()?.path;
    let path = spelled(&named);
    let relative = path
        .strip_prefix(workspace)
        // A link that leads out is itself in the project.
        .or_else(|_| named.strip_prefix(context.workspace()));
    let relative = relative.map_or("", |path| path.as_str());
    Some(relative.replace('\\', "/"))
}

/// What the calls of a turn tell of who changed files. With `hooks`, and while something
/// runs in the background, any file may have been changed at any time.
pub fn own_changes(
    checkpoints: Option<&Checkpoints>,
    context: &rune_tools::contract::ExecutionContext,
    hooks: &[rune_core::config::Hook],
    outcome: &rune_agent::turn::TurnOutcome,
) -> Own {
    let workspace = spelled(context.workspace());
    let lower = |name: String| name.to_lowercase();
    let known = checkpoints.map(|checkpoints| checkpoints.shared.lock().names.clone());
    let known: SortedMap<String, String> = known.unwrap_or_default().into_iter().collect();
    let named = |raw: &str| {
        let known = known.get(&plain(raw)).cloned();
        known
            .or_else(|| named_file(context, &workspace, raw))
            .map(lower)
    };
    let changed = rune_agent::verify::changed(&outcome.calls);
    let mut unseen = changed.unseen || !hooks.is_empty() || rune_tools::shell::background().0 > 0;
    let mut files = SortedSet::new();
    for raw in &changed.named {
        match named(raw) {
            Some(file) => {
                files.insert(file);
            }
            None => unseen = true,
        }
    }
    let after = outcome.checks.changed_after.iter();
    let commands = &changed.commands;
    Own {
        files,
        mixed: after.filter_map(|path| named(path.as_str())).collect(),
        ran: commands.iter().filter_map(|changes| changes.ran).collect(),
        changed: commands
            .iter()
            .flat_map(|changes| &changes.files)
            .map(|file| (file.to_lowercase(), file.clone()))
            .collect(),
        unseen,
    }
}

/// A path as the records of a turn have it, however a call writes it on Windows.
fn plain(raw: &str) -> String {
    if cfg!(windows) {
        raw.replace('\\', "/")
    } else {
        raw.to_owned()
    }
}

/// The same, by its whole path when it is outside.
fn named_file(
    context: &rune_tools::contract::ExecutionContext,
    workspace: &Utf8Path,
    raw: &str,
) -> Option<String> {
    let file = in_project(context, workspace, raw)?;
    if file.is_empty() {
        let elsewhere = rune_tools::resolve(context, raw).ok()?.path;
        return Some(spelled(&elsewhere).into_string());
    }
    Some(file)
}

/// What the worker publishes to the threads that wait on it.
#[derive(Default)]
struct State {
    /// The session snapshots are taken for.
    session: String,
    /// Turn of the latest start snapshot asked for, and when that was.
    requested: u64,
    began: Option<SystemTime>,
    /// Turn of the latest start snapshot taken.
    started: u64,
    /// Turns that changed files nobody can name while their start snapshot was not
    /// ready.
    late: SortedSet<u64>,
    /// What the files held that a file tool changed while the start snapshot of the
    /// turn was not ready, `None` for one that was not there.
    originals: Vec<(String, Option<Vec<u8>>)>,
    /// How the calls of the turn call the files they name, with the name each has.
    names: Vec<(String, String)>,
    latest: Option<CheckpointRecord>,
    /// How many jobs were sent when the last snapshot of a turn was asked for, rather than
    /// the preparation, which belongs to no session.
    asked: u64,
    /// Jobs sent and jobs finished, so a restore can wait for the queue to drain.
    sent: u64,
    done: u64,
    timeline: Timeline,
}

struct Shared {
    state: Mutex<State>,
    /// What was kept of files no checkpoint holds. Never taken before `state`.
    beside: Mutex<Beside>,
    ready: Condvar,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn beside(&self) -> std::sync::MutexGuard<'_, Beside> {
        self.beside.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits at most so long until something `is` so, and says whether it is.
    fn wait_for(&self, wait: Duration, is: &dyn Fn(&State) -> bool) -> bool {
        let state = self.lock();
        let waited = self
            .ready
            .wait_timeout_while(state, wait, |state| !is(state));
        is(&waited.unwrap_or_else(PoisonError::into_inner).0)
    }
}

/// Which checkpoint holds the files a command is about to change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Held {
    /// The one from before the turn.
    AtStart,
    /// One taken just now, by its commit.
    Now(String),
}

/// Characters of a commit id shown and accepted for a checkpoint.
pub const SHORT_ID: usize = 10;

/// Finds a session's checkpoint by the start of its id, and returns its turn
/// and tree.
pub fn by_id(events: &[SessionEvent], id: &str) -> Result<(u64, String)> {
    /// Shorter ids are too easily another's.
    const LEAST: usize = 7;
    let mut found: Option<(u64, &str, &str)> = None;
    for event in events {
        if let SessionEvent::WorkspaceCheckpoint {
            turn, tree, commit, ..
        } = event
            && id.len() >= LEAST
            && commit.starts_with(id)
        {
            if found.is_some_and(|(_, _, other)| other != commit) {
                return Err(RuneError::invalid_field(
                    "checkpoint",
                    format!("`{id}` is the start of more than one checkpoint; give more of it"),
                ));
            }
            found = Some((*turn, tree, commit));
        }
    }
    found
        .map(|(turn, tree, _)| (turn, tree.to_owned()))
        .ok_or_else(|| {
            RuneError::new(
                ErrorCode::NotFound,
                format!("this session has no checkpoint `{id}`"),
            )
            .with_hint("a run prints the id when it takes one; it has at least 7 characters")
        })
}

/// Says that a checkpoint was taken before a command, and how to go back to it.
pub fn taken_notice(commit: &str, command: &str, session: &str) -> String {
    let id = commit.get(..SHORT_ID).unwrap_or(commit);
    let shown: String = command.chars().take(80).collect();
    format!(
        "checkpoint {id} taken before `{shown}`; to go back: \
         rune session restore {session} --checkpoint {id}"
    )
}

/// A file a tool is about to replace that somebody else changed while the turn ran.
pub struct Replaced<'a> {
    /// The file as the model named it, and where it is.
    pub raw: &'a str,
    pub path: &'a Utf8Path,
    /// Whether the turn had changed it before them.
    pub mixed: bool,
}

/// Longest the call waits for a snapshot still being written.
const KEEP_WAIT: Duration = Duration::from_secs(10);

/// Keeps such a file as it is, in a checkpoint of the running turn or else as a copy
/// in the folder of the session, and returns what to tell the user. Nothing is to be
/// said when the checkpoint from before the turn has it.
pub fn keep_replaced(
    checkpoints: Option<&Checkpoints>,
    sessions: &Utf8Path,
    session: &str,
    workspace: &Utf8Path,
    replaced: &Replaced<'_>,
) -> Option<String> {
    let Replaced { raw, path, mixed } = replaced;
    let changed = format!("{raw} changed outside this session while the turn ran");
    if let Some(checkpoints) = checkpoints
        && let Ok(relative) = path.strip_prefix(workspace)
    {
        let file = relative.as_str().replace('\\', "/");
        let turn = checkpoints.turn();
        let before = format!("write {raw}");
        match checkpoints.hold(turn, &[file], &before, false, Some(*mixed), KEEP_WAIT) {
            Ok(Held::AtStart) => return None,
            Ok(Held::Now(commit)) => {
                let id = commit.get(..SHORT_ID).unwrap_or(&commit);
                return Some(format!(
                    "{changed}; to get it back as it was: rune session restore {session} --checkpoint {id}"
                ));
            }
            Err(_) => {}
        }
    }
    let private = rune_core::private_files::PrivateFiles::current();
    if rune_core::secrets::names_env_file(raw) || private.below(workspace, workspace).holds(path) {
        return Some(format!(
            "{changed}, and nothing is kept of what a private file held"
        ));
    }
    let folder = sessions.join(session).join("replaced");
    let number = std::fs::read_dir(&folder).map_or(0, Iterator::count);
    let name = path.file_name().unwrap_or("file");
    let copy = folder.join(number.to_string()).join(name);
    let kept = std::fs::read(path)
        .map_err(RuneError::from)
        .and_then(|bytes| rune_core::paths::write_private_bytes(&copy, &bytes));
    Some(match kept {
        Ok(()) => format!("{changed}; a copy of it as it was is in {copy}"),
        Err(error) => format!("{changed}, and what it held could not be kept: {error}"),
    })
}

/// What the turns of a session changed.
#[derive(Debug, Default)]
pub struct SessionChanges {
    pub files: Vec<ChangedFile>,
    /// Turns whose first snapshot came late, so that what they changed before it
    /// is not known.
    pub late: Vec<u64>,
    /// Whether a snapshot is still being written, and nothing is known yet.
    pub unfinished: bool,
}

/// A file the turns of a session changed.
#[derive(Debug, PartialEq, Eq)]
pub struct ChangedFile {
    /// Relative to the workspace, with `/` between its parts.
    pub path: String,
    /// What it was before the first of them.
    pub was: Was,
    /// The id of what it held then, by [`rune_session::shadow::blob_id`].
    pub object: Option<String>,
    /// Whether it can be run now, where that changed.
    pub runs: Option<bool>,
    /// The commit another repository in its place is at.
    pub repository: Option<String>,
}

/// What was in the place of a changed file.
#[derive(Debug, PartialEq, Eq)]
pub enum Was {
    Absent,
    File(HeldFile),
    /// A link, with where it led.
    Link(HeldFile),
    /// A file no snapshot holds, for its size.
    Large,
    /// What nothing was kept of, for this reason.
    NotKept(String),
    /// Another repository.
    Repository,
}

/// Takes snapshots on one background thread, in the order asked.
pub struct Checkpoints {
    /// None asks only that the store is brought up to date.
    sender: Option<Sender<Option<Job>>>,
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    shadow: Arc<Mutex<Shadow>>,
    /// The folder of it and the project, which are known also while a snapshot is written.
    store: Utf8PathBuf,
    workspace: Utf8PathBuf,
    record: Record,
}

impl Checkpoints {
    pub fn start(shadow: Shadow, session: String, record: Record, notify: Notify) -> Self {
        Self::spawn(shadow, session, record, notify, Duration::ZERO)
    }

    /// Starts a worker that sleeps for `delay` before each snapshot.
    #[cfg(test)]
    pub fn start_with_delay(
        shadow: Shadow,
        session: String,
        record: Record,
        notify: Notify,
        delay: Duration,
    ) -> Self {
        Self::spawn(shadow, session, record, notify, delay)
    }

    fn spawn(
        shadow: Shadow,
        session: String,
        record: Record,
        notify: Notify,
        delay: Duration,
    ) -> Self {
        let shared = Arc::new(Shared {
            beside: Mutex::new(beside_of(
                &shadow.session_folder(&session),
                shadow.workspace(),
            )),
            state: Mutex::new(State {
                session,
                ..State::default()
            }),
            ready: Condvar::new(),
        });
        let (sender, receiver) = channel::unbounded::<Option<Job>>();
        let worker_shared = Arc::clone(&shared);
        let store = shadow.git_dir().to_owned();
        let workspace = shadow.workspace().to_owned();
        let shadow = Arc::new(Mutex::new(shadow));
        let worker_shadow = Arc::clone(&shadow);
        let worker_record = Arc::clone(&record);
        let worker = std::thread::Builder::new()
            .name("rune-checkpoints".to_owned())
            .spawn(move || {
                let mut reported = false;
                let mut capped = false;
                for job in receiver {
                    if !delay.is_zero() {
                        std::thread::sleep(delay);
                    }
                    let shadow = worker_shadow.lock().unwrap_or_else(PoisonError::into_inner);
                    let session = worker_shared.lock().session.clone();
                    let mut outcome = match &job {
                        Some(job) => take(&shadow, &session, &worker_record, &worker_shared, job),
                        None => shadow.stage().map(|_| ()),
                    };
                    if outcome.is_err()
                        && let Some(job) = &job
                    {
                        give_up(&worker_record, &worker_shared, job);
                    }
                    let ends = job
                        .as_ref()
                        .is_some_and(|job| job.boundary == Boundary::End);
                    if outcome.is_ok() && ends && !capped {
                        capped = true;
                        outcome = shadow.enforce_cap(&session, STORE_CAP);
                    }
                    drop(shadow);
                    {
                        let mut state = worker_shared.lock();
                        state.done = state.done.saturating_add(1);
                    }
                    worker_shared.ready.notify_all();
                    if let Err(error) = outcome
                        && !reported
                    {
                        reported = true;
                        notify(format!("checkpoint failed: {}", error.message()));
                    }
                }
            })
            .ok();
        if worker.is_none() {
            // Without a worker nothing would mark a start snapshot taken.
            shared.lock().started = u64::MAX;
        }
        Self {
            sender: worker.as_ref().map(|_| sender),
            shared,
            worker,
            shadow,
            store,
            workspace,
            record,
        }
    }

    /// Goes on for `session`, from the checkpoints and restores it recorded.
    ///
    /// Turn numbers start over or repeat in another session, so nothing known
    /// of the one before may answer for them. Only the files can carry over:
    /// with `same_files`, what the workspace was last known to hold.
    pub fn follow(&self, session: &str, mut timeline: Timeline, same_files: bool) {
        let mut state = self.shared.lock();
        if same_files && state.timeline.current.is_some() {
            timeline.current = state.timeline.current.take();
        }
        session.clone_into(&mut state.session);
        state.timeline = timeline;
        // The next turn records its start even when no file changed since, and
        // is waited for although an earlier session counted further.
        state.latest = None;
        state.late.clear();
        state.originals.clear();
        state.requested = 0;
        if self.worker.is_some() {
            state.started = 0;
        }
    }

    /// Waits until the snapshots of turns are written, so none of them is
    /// recorded in a session opened next.
    pub fn settle(&self) {
        self.shared
            .wait_for(RESTORE_WAIT, &|state| state.done >= state.asked);
    }

    /// Waits a moment for the snapshots of turns or, for a step `back` or forward, for all.
    /// Where that is not enough, returns a thread that ends when they are written: somebody
    /// has to keep the terminal alive meanwhile.
    pub fn still_writing(&self, back: bool) -> Option<JoinHandle<()>> {
        /// How long that goes without a word.
        const QUIET: Duration = Duration::from_millis(300);
        let written = move |state: &State| {
            let timeline = &state.timeline;
            let steps = timeline.undo_target().is_some() || timeline.redo_target().is_some();
            state.done >= state.asked && (!back || !steps || state.done >= state.sent)
        };
        if self.shared.wait_for(QUIET, &written) {
            return None;
        }
        let shared = Arc::clone(&self.shared);
        let wait = move || {
            shared.wait_for(Duration::MAX, &written);
        };
        crate::on_thread("rune-waiting", Box::new(wait)).ok()
    }

    fn session(&self) -> String {
        self.shared.lock().session.clone()
    }

    /// Goes on for session `id` from what its log holds, so that the turns of an
    /// earlier run can be undone. `same_files` says that the session goes on from
    /// the files as they are. Returns what the user has to know.
    pub fn follow_log(
        &self,
        paths: &rune_core::paths::Paths,
        id: &rune_core::id::SessionId,
        same_files: bool,
    ) -> Option<&'static str> {
        let events: Vec<SessionEvent> = rune_session::store::load_read_only(&paths.session_dir(id))
            .map(|log| log.events.into_iter().map(|frame| frame.event).collect())
            .unwrap_or_default();
        let mut timeline = Timeline::from_events(&events);
        // The store is not needed for that, which the preparation can have for long.
        let mut beside = beside_of(&paths.session_dir(id), &self.workspace);
        timeline.know_beside(&mut beside);
        let session = id.as_str();
        let cut_off = take_up_cut_off(
            &self.store,
            session,
            &mut timeline,
            &mut beside,
            &self.record,
        );
        *self.shared.beside() = beside;
        self.follow(id.as_str(), timeline, same_files);
        cut_off.ok().flatten()
    }

    /// Does what the last step in this direction left: it was cut off, or files could not
    /// be written. Returns what came of it and whether it was cut off, or nothing where
    /// nothing is left that could be done.
    fn do_the_rest(
        &self,
        redo: bool,
        dry_run: bool,
    ) -> Result<Option<(RestoreRequest, Restored, bool)>> {
        let way = if redo { Way::Forward } else { Way::Back };
        let mut cut_off = false;
        if Shadow::noted(&self.store, &self.session()).is_some() && self.wait_idle(RESTORE_WAIT) {
            // One that failed in this run is taken up as one of an earlier run.
            let mut timeline = self.timeline();
            let session = self.session();
            let mut beside = self.shared.beside();
            take_up_cut_off(
                &self.store,
                &session,
                &mut timeline,
                &mut beside,
                &self.record,
            )?;
            drop(beside);
            self.shared.lock().timeline = timeline;
        }
        let outcome = self.restore(
            &mut |timeline| {
                let shadow = Shadow::noted(&self.store, &self.session());
                let half = shadow.as_ref().and_then(halfway);
                cut_off = half.is_some_and(|(of, _)| of == way);
                let beside = self.shared.beside();
                let undone = |turn| timeline.undone.contains(&turn);
                let last = timeline.redo.last();
                // What came between has made an end of it.
                let of_last = |turn| last.is_some_and(|step| step.turns.contains(&turn));
                let turns = if redo {
                    beside.waiting(undone)
                } else {
                    beside.stuck(|turn| undone(turn) && of_last(turn))
                };
                if !cut_off && !beside.can_go_on(&turns, way) {
                    return Ok(None);
                }
                let turn = if redo {
                    turns.last().map_or(timeline.running, |of| of.turn)
                } else {
                    last.and_then(|step| step.turns.first().copied())
                        .unwrap_or(timeline.running)
                };
                Ok(Some(RestoreRequest {
                    turn,
                    target: String::new(),
                    direction: if redo {
                        RestoreDirection::Redo
                    } else {
                        RestoreDirection::Undo
                    },
                    by_id: false,
                    rest: true,
                }))
            },
            false,
            dry_run,
        )?;
        Ok(match outcome {
            Some((request, RestoreReport::Done(restored))) => Some((request, restored, cut_off)),
            _ => None,
        })
    }

    /// Whether the last step back left files that could go back.
    fn has_rest(&self) -> bool {
        let timeline = self.timeline();
        let beside = self.shared.beside();
        beside.can_go_on(
            &beside.stuck(|turn| timeline.undone.contains(&turn)),
            Way::Back,
        )
    }

    /// The files that turns changed that are taken back, and that are not back.
    fn still_missed(&self) -> Vec<Missed> {
        let timeline = self.timeline();
        let beside = self.shared.beside();
        beside.still_missed(&beside.stuck(|turn| timeline.undone.contains(&turn)))
    }

    /// The session's checkpoints and restores so far.
    pub fn timeline(&self) -> Timeline {
        self.shared.lock().timeline.clone()
    }

    /// Blocks until every queued snapshot is written, at most `wait`.
    /// Returns false on timeout.
    pub fn wait_idle(&self, wait: Duration) -> bool {
        self.shared
            .wait_for(wait, &|state| state.done >= state.sent)
    }

    /// Waits for queued snapshots, then restores for the request `choose` picks.
    ///
    /// `choose` sees the timeline and returns None when there is nothing to do.
    pub fn restore(
        &self,
        choose: &mut dyn FnMut(&Timeline) -> Result<Option<RestoreRequest>>,
        force: bool,
        dry_run: bool,
    ) -> Result<Option<(RestoreRequest, RestoreReport)>> {
        let of_turns = |state: &State| state.done >= state.asked;
        let busy = || {
            RuneError::new(
                ErrorCode::LimitExceeded,
                "a checkpoint is still being written; try again in a moment",
            )
        };
        if !self.shared.wait_for(RESTORE_WAIT, &of_turns) {
            return Err(busy());
        }
        let mut timeline = self.timeline();
        let Some(request) = choose(&timeline)? else {
            return Ok(None);
        };
        // The preparation has the store for as long as it takes.
        if !self.wait_idle(RESTORE_WAIT) {
            return Err(busy());
        }
        let shadow = self.shadow.lock().unwrap_or_else(PoisonError::into_inner);
        let session = self.session();
        let stores = Stores {
            shadow: &shadow,
            session: &session,
            beside: &mut self.shared.beside(),
            record: &self.record,
        };
        let report = restore_to(stores, &mut timeline, &request, force, dry_run)?;
        let mut state = self.shared.lock();
        state.timeline = timeline;
        if matches!(report, RestoreReport::Done(_)) && !dry_run {
            // The next turn starts from other files than the last checkpoint has.
            state.latest = None;
        }
        Ok(Some((request, report)))
    }

    /// The newest turn that changed files and of which no snapshot could be taken.
    fn unsaved(&self) -> Option<u64> {
        let timeline = self.timeline();
        let known = |turn| timeline.undone.contains(&turn) || timeline.changed.contains(&turn);
        self.shared.beside().unknown(known)
    }

    /// What the turns of this session changed, by whatever means. `running` says
    /// that a turn is at work, whose changes are read from the files as they are
    /// now. A file of more than `largest` bytes is told by its size.
    ///
    /// Waits at most `wait` for a snapshot still being written, and says when that
    /// was not enough.
    pub fn changed_files(
        &self,
        running: bool,
        largest: usize,
        wait: Duration,
    ) -> Result<SessionChanges> {
        let asked = Instant::now();
        let mut found = SessionChanges::default();
        // The worker has the store for as long as a snapshot takes, which is
        // minutes the first time in a large project.
        let shadow = loop {
            if self.wait_idle(wait.saturating_sub(asked.elapsed()))
                && let Ok(shadow) = self.shadow.try_lock()
            {
                break shadow;
            }
            if asked.elapsed() >= wait {
                found.unfinished = true;
                return Ok(found);
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let timeline = self.timeline();
        found.late = timeline.late();
        let mut spans = timeline.spans();
        if running {
            let start = timeline
                .starts
                .get(&self.turn())
                .map(|start| start.tree.as_str())
                .or_else(|| timeline.current());
            if let Some(start) = start {
                spans.push((start.to_owned(), shadow.stage()?.0));
            }
        }
        // As it was before the first span that touched it, and after the last.
        let mut files: SortedMap<String, Touched> = SortedMap::new();
        for file in shadow.touched(&spans)?.into_iter().flatten() {
            match files.get_mut(&file.path) {
                Some(first) => first.after = file.after,
                None => {
                    files.insert(file.path.clone(), file);
                }
            }
        }
        let objects: Vec<&str> = files
            .values()
            .filter_map(|file| file.before.as_ref())
            .filter(|entry| !entry.is_repository())
            .map(|entry| entry.object.as_str())
            .collect();
        let held = shadow.contents(&objects, largest)?;
        found.files = files
            .into_values()
            .filter(|file| {
                // Another repository is told by its commit alone.
                let repository =
                    |file: &Option<Entry>| file.as_ref().is_some_and(Entry::is_repository);
                !(repository(&file.before) && file.before == file.after)
            })
            .map(|file| ChangedFile {
                object: file.before.as_ref().map(|entry| entry.object.clone()),
                was: match &file.before {
                    _ if file.was_large => Was::Large,
                    None => Was::Absent,
                    Some(entry) if entry.is_repository() => Was::Repository,
                    Some(entry) => match held.get(&entry.object).cloned() {
                        // The store lost it.
                        None => Was::Large,
                        Some(content) if entry.is_link() => Was::Link(content),
                        Some(content) => Was::File(content),
                    },
                },
                runs: match (&file.before, &file.after) {
                    (Some(before), Some(after)) if before.runs() != after.runs() => {
                        Some(after.runs())
                    }
                    _ => None,
                },
                repository: file
                    .after
                    .filter(Entry::is_repository)
                    .map(|entry| entry.object),
                path: file.path,
            })
            .collect();
        // The snapshots hold nothing of these.
        let beside = self
            .shared
            .beside()
            .before(|turn| !timeline.undone.contains(&turn));
        for (path, before) in beside {
            // One left out for its size may be told of there, by its name alone.
            found
                .files
                .retain(|file| file.path != path || !matches!(file.was, Was::Absent | Was::Large));
            if found.files.iter().any(|file| file.path == path) {
                continue;
            }
            let bytes = before.as_ref().ok().and_then(Option::as_ref);
            found.files.push(ChangedFile {
                object: bytes.map(|bytes| rune_session::shadow::blob_id(bytes)),
                was: match before {
                    Ok(None) => Was::Absent,
                    Ok(Some(bytes)) if bytes.len() > largest => Was::File(Err(bytes.len())),
                    Ok(Some(bytes)) => Was::File(Ok(bytes)),
                    Err(was) => was,
                },
                runs: None,
                repository: None,
                path,
            });
        }
        Ok(found)
    }

    /// Starts storing the project in the background, before any turn needs it.
    /// The first time that reads every file git does not hold already.
    pub fn prepare(&self) {
        self.queue(None);
    }

    /// Queues the start snapshot of `turn`.
    pub fn turn_started(&self, turn: u64) {
        {
            let mut state = self.shared.lock();
            state.requested = turn;
            state.began = Some(SystemTime::now());
            state.names.clear();
            state.originals.clear();
        }
        self.shared.beside().begin(turn);
        self.send(turn, Boundary::Start, None);
    }

    /// The turn of the latest start snapshot asked for.
    pub fn turn(&self) -> u64 {
        self.shared.lock().requested
    }

    /// Called before something can change files. The `first` time in a turn it waits for
    /// the turn's start snapshot, and has `say` tell the user why that takes long, or
    /// that it took too long.
    ///
    /// While there is no snapshot, what the files of the `change` hold is kept, and becomes
    /// part of it. What no snapshot will have is kept in any case.
    pub fn before_change(
        &self,
        first: bool,
        workspace: &Utf8Path,
        mut change: Change,
        say: &dyn Fn(String),
    ) {
        if first {
            self.wait_saying(QUIET_WAIT, CHANGE_WAIT, say);
        }
        self.shared.lock().names.append(&mut change.names);
        let mut missed = Vec::new();
        if let Some((line, _)) = &change.line
            && crate::gone::is_unclear(line)
        {
            let mut state = self.shared.lock();
            let turn = state.requested;
            state.timeline.unclear.insert(turn);
        }
        if let Some((line, directory)) = &change.line
            && let Some(dialect) = rune_policy::effects::Dialect::of(&rune_exec::shell().0)
        {
            let stored = std::cell::OnceCell::new();
            let named = crate::gone::named_by(
                line,
                &crate::gone::Place {
                    workspace: &spelled(workspace),
                    directory: directory.as_deref(),
                    dialect,
                    held: &|file| stored.get_or_init(|| self.stored()).contains(file),
                },
            );
            change.files.extend(named.files);
            missed = named.missed;
        }
        if !change.files.is_empty() || !missed.is_empty() {
            tell_others(&self.store, &self.session(), &change.files);
            self.shared.beside().remember(&change.files, &missed);
        }
        let mut files = change.files;
        files.retain(|file| !Utf8Path::new(file).is_absolute());
        self.keep_originals(workspace, (!change.any).then_some(files), say);
    }

    /// The files that commands were found to have changed and no checkpoint takes: those
    /// in a repository of their own, and those that are too large.
    fn not_kept(&self, own: &Own) -> Vec<Missed> {
        let workspace = self.workspace.as_path();
        let mut found = Vec::new();
        for file in own.changed.values() {
            let large = std::fs::symlink_metadata(workspace.join(file))
                .is_ok_and(|meta| meta.len() > rune_session::shadow::LARGE_FILE_BYTES);
            let why = if let Some(repository) = repository_of(workspace, file) {
                format!("it is in the repository {repository}/")
            } else if large {
                crate::beside::NEW_AND_LARGE.to_owned()
            } else {
                continue;
            };
            found.push(Missed {
                path: file.clone(),
                why,
            });
        }
        if !found.is_empty() {
            let stored = self.stored();
            let beside = self.shared.beside();
            // The large ones that were there are looked at with the last snapshot.
            found.retain(|missed| {
                !stored.contains(&missed.path)
                    && !beside.left_out().any(|file| *file == missed.path)
            });
        }
        found
    }

    /// The files the first snapshot of the turn holds as they were before it, or none
    /// where it does not tell.
    fn stored(&self) -> SortedSet<String> {
        {
            let state = self.shared.lock();
            if state.started < state.requested || state.late.contains(&state.requested) {
                return SortedSet::new();
            }
        }
        let mut stored = rune_session::shadow::stored_names(&self.store);
        for left_out in self.shared.beside().left_out() {
            stored.remove(left_out);
        }
        stored
    }

    fn keep_originals(
        &self,
        workspace: &Utf8Path,
        files: Option<Vec<String>>,
        say: &dyn Fn(String),
    ) {
        /// Most bytes kept of the files of a turn.
        const MOST: usize = 64 * 1024 * 1024;
        let mut state = self.shared.lock();
        if state.started >= state.requested {
            return;
        }
        let held = |state: &State| -> usize {
            let kept = state.originals.iter().filter_map(|(_, kept)| kept.as_ref());
            kept.map(Vec::len).sum()
        };
        if let Some(files) = files.filter(|_| held(&state) < MOST) {
            for file in files {
                // One that cannot be read is not taken for one that is not there.
                if !state.originals.iter().any(|(kept, _)| *kept == file)
                    && let Ok(before) = rune_core::paths::content_of(&workspace.join(&file))
                {
                    state.originals.push((file, before));
                }
            }
            return;
        }
        let turn = state.requested;
        if state.late.insert(turn) {
            drop(state);
            say(format!(
                "what turn {turn} changes cannot be undone: the project is not saved yet, and a command can change any file"
            ));
        }
    }

    fn wait_saying(&self, quiet: Duration, most: Duration, say: &dyn Fn(String)) {
        if self.start_taken(quiet) {
            return;
        }
        say("saving the project for undo, which takes a moment the first time".to_owned());
        if !self.wait_for_start(most.saturating_sub(quiet)) {
            say(
                "going on meanwhile: until it is saved, undo covers what the file tools change"
                    .to_owned(),
            );
        }
    }

    /// Whether the start snapshot of the current turn is written within `wait`.
    fn start_taken(&self, wait: Duration) -> bool {
        self.shared
            .wait_for(wait, &|state| state.started >= state.requested)
    }

    /// Blocks until the start snapshot of the current turn is written, at most `wait`.
    /// Returns false on timeout.
    pub fn wait_for_start(&self, wait: Duration) -> bool {
        self.start_taken(wait)
    }

    /// Makes sure a checkpoint of `turn` holds each of `files` exactly as it is
    /// now, taking one before the command `before` when none does yet.
    ///
    /// `untouched` says that nothing in the turn has changed a file so far. A
    /// first checkpoint is then also the state the turn started from. `mixed` is
    /// given when somebody else had changed the files, and says whether the turn had
    /// before them; a checkpoint taken now records it.
    /// Waits at most `wait` for snapshots still being written. An error says why
    /// the files are not held, in words that follow a colon.
    pub fn hold(
        &self,
        turn: u64,
        files: &[String],
        before: &str,
        untouched: bool,
        mixed: Option<bool>,
        wait: Duration,
    ) -> std::result::Result<Held, String> {
        /// Longest command kept in the record of a checkpoint.
        const COMMAND_CHARS: usize = 200;
        let failed =
            |error: &RuneError| format!("no checkpoint could be made ({})", error.message());
        self.shared.beside().begin(turn);
        if !self.wait_idle(wait) {
            return Err("the checkpoint of this turn is not ready yet".to_owned());
        }
        let shadow = self.shadow.lock().unwrap_or_else(PoisonError::into_inner);
        let start = self
            .timeline()
            .before_turn(turn)
            .filter(|start| start.complete);
        if let Some(start) = &start
            && shadow
                .first_not_held(&start.tree, files)
                .map_err(|error| failed(&error))?
                .is_none()
        {
            return Ok(Held::AtStart);
        }
        let (tree, skipped) = shadow.stage().map_err(|error| failed(&error))?;
        if let Some(NotHeld { file, listed }) = shadow
            .first_not_held(&tree, files)
            .map_err(|error| failed(&error))?
        {
            // A repository without a commit is listed as a folder.
            let left_out = |skipped: &String| {
                *skipped == file || (skipped.ends_with('/') && file.starts_with(skipped))
            };
            return Err(if skipped.iter().any(left_out) {
                format!("`{file}` is too large for a checkpoint or cannot be read for one")
            } else if shadow.leaves_out(&file) {
                format!("`{file}` is a private file, which no checkpoint holds")
            } else if listed {
                format!("git would store `{file}` changed, so no checkpoint holds it as it is")
            } else if let Some(repository) = repository_of(shadow.workspace(), &file) {
                format!("`{file}` is in the repository `{repository}`, which no checkpoint holds")
            } else {
                format!("git ignores `{file}`, so no checkpoint holds it")
            });
        }
        let snapshot = shadow
            .commit(
                &self.session(),
                &format!("turn {turn} middle"),
                tree,
                skipped,
            )
            .map_err(|error| failed(&error))?;
        let commit = snapshot.commit.clone();
        let checkpoint = CheckpointRecord {
            turn,
            // A version that does not know of these takes it for an end, which
            // the turn's real end then replaces.
            boundary: Boundary::End,
            snapshot,
            complete: untouched || start.is_some(),
            before: Some(before.chars().take(COMMAND_CHARS).collect()),
            outside: mixed.map(|_| files.to_vec()).unwrap_or_default(),
            mixed: mixed.unwrap_or_default(),
            unheld: Vec::new(),
        };
        let event = checkpoint.event();
        (self.record)(event.clone()).map_err(|error| failed(&error))?;
        let mut state = self.shared.lock();
        state.timeline.apply(&event);
        state.latest = Some(checkpoint);
        Ok(Held::Now(commit))
    }

    /// Queues the end snapshot of `turn`. `own` says who changed files, where its calls
    /// tell.
    ///
    /// Returns the files it changed that undo will not bring back.
    pub fn turn_finished(&self, turn: u64, own: Option<Own>) -> Vec<Missed> {
        let more = own.as_ref().map(|own| self.not_kept(own));
        let mut missed = self.shared.beside().leave(turn, more.unwrap_or_default());
        if !missed.is_empty() {
            let stored = self.stored();
            missed.retain(|missed| !stored.contains(&missed.path));
        }
        let began = self.shared.lock().began;
        let own = began.zip(own);
        self.send(turn, Boundary::End, own);
        missed
    }

    /// The latest checkpoint written by this session.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn latest(&self) -> Option<CheckpointRecord> {
        self.shared.lock().latest.clone()
    }

    fn send(&self, turn: u64, boundary: Boundary, own: Option<(SystemTime, Own)>) {
        self.queue(Some(Job {
            turn,
            boundary,
            own,
        }));
    }

    fn queue(&self, job: Option<Job>) {
        if let Some(sender) = &self.sender {
            let mut state = self.shared.lock();
            let of_turn = job.is_some();
            if sender.send(job).is_ok() {
                state.sent = state.sent.saturating_add(1);
                if of_turn {
                    state.asked = state.sent;
                }
            }
        }
    }
}

impl Drop for Checkpoints {
    /// Waits for the queued snapshots, so the end of the last turn is kept. When
    /// there was no turn nothing is lost, so whoever leaves again does not wait.
    fn drop(&mut self) {
        self.sender.take();
        if self.shared.lock().asked == 0 {
            return;
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// What was kept of the files of a session that no checkpoint holds, by its folder.
pub fn beside_of(folder: &Utf8Path, workspace: &Utf8Path) -> Beside {
    Beside::open(folder.join(crate::beside::FOLDER), workspace)
}

/// The repository inside the project that a file is in, by its folder.
fn repository_of(workspace: &Utf8Path, file: &str) -> Option<String> {
    let mut folder = workspace.to_owned();
    let (folders, _) = file.rsplit_once('/')?;
    let mut end = 0_usize;
    for part in folders.split('/') {
        folder.push(part);
        end = end.saturating_add(part.len().saturating_add(1));
        if folder.join(".git").exists() {
            return folders.get(..end.saturating_sub(1)).map(str::to_owned);
        }
    }
    None
}

/// The files `turn` changed that the snapshot of its end does not hold, by name. `changed`
/// has those the snapshots around it tell of, and `left_out` those the last one passed over.
fn unheld(
    shadow: &Shadow,
    shared: &Shared,
    job: &Job,
    elsewhere: &SortedSet<String>,
    changed: &[Touched],
    left_out: &[String],
) -> Vec<String> {
    let same = |path: &str, file: &str| path.to_lowercase() == file.to_lowercase();
    let own = job.own.as_ref();
    shared.beside().settle(
        job.turn,
        |file, before, after| {
            changed.iter().any(|touched| {
                !touched.was_large
                    && touched.before.is_some() == before
                    && touched.after.is_some() == after
                    && same(&touched.path, file)
            })
        },
        |file, large| {
            if Utf8Path::new(file).is_absolute() {
                "it is outside this folder".to_owned()
            } else if let Some(repository) = repository_of(shadow.workspace(), file) {
                format!("it is in the repository {repository}/")
            } else if shadow.leaves_out(file) {
                "it is a private file".to_owned()
            } else if large {
                "it is over 2 MiB".to_owned()
            } else if left_out.iter().any(|left_out| same(left_out, file)) {
                "it could not be read for a checkpoint".to_owned()
            } else {
                "git ignores it".to_owned()
            }
        },
        |file| {
            // The turn had a part in each of these.
            own.is_some_and(|(began, own)| {
                own.whose(shadow.workspace(), file, *began, elsewhere, true) != Whose::Turn
            })
        },
    )
}

/// Notes a snapshot that could not be taken, so that what the turn did is not taken for
/// nothing, and what came before it not for its work.
fn give_up(record: &Record, shared: &Shared, job: &Job) {
    let (tree, turn) = {
        let state = shared.lock();
        let start = state.timeline.starts.get(&job.turn);
        let tree = start.map(|start| start.tree.clone());
        (tree.or_else(|| state.timeline.current.clone()), job.turn)
    };
    let nothing = job
        .own
        .as_ref()
        .is_some_and(|(_, own)| !own.unseen && own.files.is_empty() && own.ran.is_empty());
    if job.boundary == Boundary::End && nothing {
        return;
    }
    let Some(tree) = tree else {
        // There is none it could be told from.
        shared.lock().timeline.unsaved.insert(turn);
        return;
    };
    let unknown = CheckpointRecord {
        turn,
        boundary: job.boundary,
        snapshot: Snapshot {
            tree,
            commit: String::new(),
            parent: None,
            skipped: Vec::new(),
        },
        complete: false,
        before: None,
        outside: Vec::new(),
        mixed: false,
        unheld: Vec::new(),
    };
    let _ = record(unknown.event());
    shared.lock().timeline.apply(&unknown.event());
}

/// Takes one snapshot and records it, unless it repeats the previous one.
fn take(shadow: &Shadow, session: &str, record: &Record, shared: &Shared, job: &Job) -> Result<()> {
    let staged = shadow.stage();
    if job.boundary == Boundary::Start
        && let Ok((_, skipped)) = &staged
    {
        // Before anybody is told to go on: a command can remove one at once.
        shared.beside().note_large(skipped);
    }
    let mut originals = Vec::new();
    let (mut complete, previous) = {
        let mut state = shared.lock();
        let complete = match job.boundary {
            Boundary::Start => {
                state.started = state.started.max(job.turn);
                let late = state.late.remove(&job.turn);
                originals = std::mem::take(&mut state.originals);
                shared.ready.notify_all();
                !late
            }
            Boundary::End => true,
        };
        (
            complete,
            state
                .latest
                .as_ref()
                // The end of a turn is recorded even when nothing changed since
                // a checkpoint in its middle: only the end tells what it did.
                .filter(|record| record.before.is_none())
                .map(|record| record.snapshot.tree.clone()),
        )
    };
    let (mut tree, skipped) = staged?;
    if complete {
        match shadow.with_originals(&tree, &originals) {
            Ok(before) => tree = before,
            Err(_) => complete = false,
        }
    }
    let mut unheld = Vec::new();
    let mut touched = Vec::new();
    // What the turn started from is known for sure, or only what it was taken for late:
    // enough to say what the snapshots hold.
    let (sure, start) = {
        let timeline = &shared.lock().timeline;
        let sure = timeline.start_of(job.turn);
        let late = timeline.starts.get(&job.turn);
        let start = late.map(|start| start.tree.clone());
        (sure.is_some(), start.or(sure))
    };
    let elsewhere = job.own.as_ref().map(|(began, _)| {
        // By the time the first snapshot was asked for.
        told_by_others(shadow.git_dir(), session, *began)
    });
    let elsewhere = elsewhere.unwrap_or_default();
    if job.boundary == Boundary::Start {
        // Whoever goes on has made an end of a step that was cut off.
        shadow.end_restore(session);
    } else if let Some(start) = start {
        let own = job.own.as_ref();
        if own.is_none_or(|(_, own)| own.unseen || !own.ran.is_empty()) {
            let theirs = |file: &str| {
                own.is_some_and(|(began, own)| {
                    let whose = own.whose(shadow.workspace(), file, *began, &elsewhere, false);
                    whose != Whose::Turn
                })
            };
            shared.beside().add_large(job.turn, &skipped, theirs);
        }
        let beside = shared.beside().has(job.turn);
        if start != tree && (beside || (sure && job.own.is_some())) {
            touched = shadow.touched(&[(start, tree.clone())])?;
        }
        if beside {
            let changed = touched.first().map(Vec::as_slice).unwrap_or_default();
            unheld = self::unheld(shadow, shared, job, &elsewhere, changed, &skipped);
        }
    }
    if complete && unheld.is_empty() && previous.as_deref() == Some(tree.as_str()) {
        return Ok(());
    }
    let (mut outside, mut mixed) = (Vec::new(), Vec::new());
    if let Some((began, own)) = job.own.as_ref().filter(|_| sure) {
        let mut of_turn = !unheld.is_empty();
        for file in touched.into_iter().flatten() {
            match own.whose(shadow.workspace(), &file.path, *began, &elsewhere, false) {
                Whose::Turn => of_turn = true,
                Whose::Others => outside.push(file.path),
                Whose::Both => mixed.push(file.path),
            }
        }
        if !of_turn && mixed.is_empty() && !outside.is_empty() {
            // The turn changed nothing, and what there is counts as done after it.
            return Ok(());
        }
        if outside.len().max(mixed.len()) > MOST_OUTSIDE {
            outside.clear();
            mixed = vec![ALL.to_owned()];
        }
    }
    let side = match job.boundary {
        Boundary::Start => "start",
        Boundary::End => "end",
    };
    let message = format!("turn {} {side}", job.turn);
    let snapshot = shadow.commit(session, &message, tree, skipped)?;
    if !mixed.is_empty() {
        // Told by a checkpoint of their own, with the same files.
        let both = CheckpointRecord {
            turn: job.turn,
            boundary: job.boundary,
            snapshot: snapshot.clone(),
            complete,
            before: Some("the end of the turn".to_owned()),
            outside: mixed,
            mixed: true,
            unheld: Vec::new(),
        };
        record(both.event())?;
        shared.lock().timeline.apply(&both.event());
    }
    let checkpoint = CheckpointRecord {
        turn: job.turn,
        boundary: job.boundary,
        snapshot,
        complete,
        before: None,
        outside,
        mixed: false,
        unheld,
    };
    let event = checkpoint.event();
    record(event.clone())?;
    let mut state = shared.lock();
    state.timeline.apply(&event);
    state.latest = Some(checkpoint);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune_core::paths::Paths;

    /// A temporary git repository and a state root outside it.
    struct Fixture {
        _root: tempfile::TempDir,
        workspace: Utf8PathBuf,
        paths: Paths,
    }

    fn git_present() -> bool {
        let present = std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success());
        if !present {
            eprintln!("skipped: git is not installed");
        }
        present
    }

    /// Runs git in the real repository with a fixed identity.
    fn real_git(workspace: &Utf8Path, args: &[&str]) -> Vec<u8> {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(workspace)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    fn fixture() -> Fixture {
        let root = tempfile::tempdir().expect("tempdir");
        // On Windows a canonical path has the `\\?\` form, which git refuses;
        // the store and the work tree must still reach git in a form it takes.
        let base = Utf8PathBuf::from_path_buf(root.path().canonicalize().expect("canonical"))
            .expect("utf8");
        let workspace = base.join("work");
        std::fs::create_dir(&workspace).expect("workspace");
        real_git(&workspace, &["init", "-q"]);
        std::fs::write(workspace.join("a.txt"), "a\n").expect("file");
        real_git(&workspace, &["add", "-A"]);
        real_git(&workspace, &["commit", "-qm", "init"]);
        let paths = Paths {
            config_root: base.join("config"),
            state_root: base.join("state"),
            data_root: base.join("data"),
        };
        Fixture {
            _root: root,
            workspace,
            paths,
        }
    }

    fn open(fixture: &Fixture) -> Shadow {
        Shadow::open(&fixture.paths, &fixture.workspace)
            .expect("open")
            .expect("a git workspace has a shadow")
    }

    fn checkpoint(turn: u64, boundary: Boundary, tree: &str) -> SessionEvent {
        SessionEvent::WorkspaceCheckpoint {
            turn,
            boundary,
            tree: tree.to_owned(),
            commit: format!("commit-{tree}"),
            parent: None,
            skipped: Vec::new(),
            complete: true,
            before: None,
            outside: Vec::new(),
            mixed: false,
            unheld: Vec::new(),
        }
    }

    fn restored(turn: u64, direction: RestoreDirection, target: &str, saved: &str) -> SessionEvent {
        SessionEvent::Restored {
            turn,
            direction,
            target: target.to_owned(),
            saved: saved.to_owned(),
            left: None,
        }
    }

    /// What a review shows: also what a command changed, in any turn, and
    /// nothing the user did between two turns.
    #[test]
    fn the_files_the_turns_changed_are_known_with_what_they_held() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let (checkpoints, _) = worker(&fixture, Duration::ZERO);
        let wait = Duration::from_secs(60);
        let write = |name: &str, text: &str| {
            std::fs::write(fixture.workspace.join(name), text).expect("file");
        };
        let changed = |running: bool| {
            let found = checkpoints
                .changed_files(running, 10, wait)
                .expect("changes");
            assert!(!found.unfinished && found.late.is_empty());
            let files = found.files.into_iter();
            files.map(|file| (file.path, file.was)).collect::<Vec<_>>()
        };
        let turn = |number: u64, work: &dyn Fn()| {
            checkpoints.turn_started(number);
            assert!(checkpoints.wait_idle(wait));
            work();
            checkpoints.turn_finished(number, None);
            assert!(checkpoints.wait_idle(wait));
        };
        assert!(changed(false).is_empty());
        write("large.txt", "more than ten bytes\n");
        turn(1, &|| write("a.txt", "one\n"));
        write("own.txt", "typed by the user\n");
        turn(2, &|| {
            write("a.txt", "two\n");
            write("new.txt", "x\n");
            write("large.txt", "y\n");
        });
        let expected = |own: bool| {
            let mut files = vec![
                ("a.txt".to_owned(), Was::File(Ok(b"a\n".to_vec()))),
                ("large.txt".to_owned(), Was::File(Err(20))),
                ("new.txt".to_owned(), Was::Absent),
            ];
            if own {
                files.push(("own.txt".to_owned(), Was::File(Err(18))));
            }
            files
        };
        assert_eq!(changed(false), expected(false));

        // The turn at work is read from the files as they are.
        checkpoints.turn_started(3);
        assert!(checkpoints.wait_idle(wait));
        write("own.txt", "changed\n");
        assert_eq!(changed(false), expected(false));
        assert_eq!(changed(true), expected(true));
    }

    /// The store is taken for as long as a snapshot is written, and whoever asked
    /// meanwhile stood still until it was done.
    #[test]
    fn nobody_waits_long_for_a_snapshot_to_say_what_changed() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let (checkpoints, _) = worker(&fixture, Duration::ZERO);
        let busy = checkpoints.shadow.lock().expect("store");
        let asked = Instant::now();
        let found = checkpoints
            .changed_files(false, 10, Duration::from_millis(50))
            .expect("changes");
        assert!(found.unfinished && found.files.is_empty());
        assert!(asked.elapsed() < Duration::from_secs(5));
        drop(busy);
    }

    #[test]
    fn a_turn_whose_first_snapshot_came_late_is_named() {
        let mut late = checkpoint(2, Boundary::Start, "t1");
        if let SessionEvent::WorkspaceCheckpoint { complete, .. } = &mut late {
            *complete = false;
        }
        let events = [
            checkpoint(1, Boundary::Start, "t0"),
            checkpoint(1, Boundary::End, "t1"),
            late,
            checkpoint(2, Boundary::End, "t2"),
        ];
        let mut timeline = Timeline::from_events(&events);
        assert_eq!(timeline.late(), [2]);
        timeline.apply(&restored(2, RestoreDirection::Undo, "t1", "saved"));
        assert!(timeline.late().is_empty());
    }

    #[test]
    fn the_changes_of_an_undone_turn_are_not_among_the_spans() {
        let mut timeline = Timeline::from_events(&[
            checkpoint(1, Boundary::Start, "t0"),
            checkpoint(1, Boundary::End, "t1"),
            checkpoint(2, Boundary::Start, "t1b"),
            checkpoint(2, Boundary::End, "t2"),
        ]);
        let span = |from: &str, to: &str| (from.to_owned(), to.to_owned());
        let both = [span("t0", "t1"), span("t1b", "t2")];
        assert_eq!(timeline.spans(), both);
        timeline.apply(&restored(2, RestoreDirection::Undo, "t1b", "saved-2"));
        assert_eq!(timeline.spans(), both[..1]);
        timeline.apply(&restored(2, RestoreDirection::Redo, "saved-2", "saved-r"));
        assert_eq!(timeline.spans(), both);
    }

    #[test]
    fn the_turns_of_another_folder_are_not_undone_in_this_one() {
        let works_in = |folder: &str| SessionEvent::WorkspaceSet {
            workspace: folder.to_owned(),
        };
        let mut events = vec![
            works_in("/old"),
            checkpoint(1, Boundary::Start, "t0"),
            checkpoint(1, Boundary::End, "t1"),
            // A copy of a session names its folder again.
            works_in("/old"),
        ];
        let undo = |events: &[SessionEvent]| Timeline::from_events(events).undo_target();
        assert_eq!(undo(&events), Some((1, "t0".to_owned())));
        events.push(works_in("/new"));
        assert_eq!(undo(&events), None);
        // It is still known where they were.
        let left = Timeline::from_events(&events).left_behind();
        assert_eq!(left, Some(("/old".to_owned(), 1)));
        events.push(checkpoint(2, Boundary::Start, "n1"));
        events.push(checkpoint(2, Boundary::End, "n2"));
        assert_eq!(undo(&events), Some((2, "n1".to_owned())));
        // Back in the first one, what was done there can be taken back again.
        events.push(works_in("/old"));
        assert_eq!(undo(&events), Some((1, "t0".to_owned())));
        let left = Timeline::from_events(&events).left_behind();
        assert_eq!(left, Some(("/new".to_owned(), 2)));
    }

    #[test]
    fn timeline_steps_back_over_turns_without_changes() {
        // Turns 1 and 3 changed files; turn 2 recorded nothing because its
        // trees repeated the previous checkpoint.
        let events = vec![
            checkpoint(1, Boundary::Start, "t0"),
            checkpoint(1, Boundary::End, "t1"),
            checkpoint(3, Boundary::End, "t3"),
        ];
        let mut timeline = Timeline::from_events(&events);
        assert_eq!(timeline.undo_target(), Some((3, "t1".to_owned())));
        assert_eq!(
            timeline.before_turn(2).map(|start| start.tree),
            Some("t1".to_owned())
        );
        timeline.apply(&restored(3, RestoreDirection::Undo, "t1", "saved-3"));
        assert_eq!(timeline.undo_target(), Some((1, "t0".to_owned())));
        assert_eq!(timeline.redo_target(), Some((3, "saved-3".to_owned())));
        timeline.apply(&restored(1, RestoreDirection::Undo, "t0", "saved-1"));
        assert_eq!(timeline.undo_target(), None);
        assert_eq!(timeline.redo_target(), Some((1, "saved-1".to_owned())));
        timeline.apply(&restored(1, RestoreDirection::Redo, "saved-1", "saved-r"));
        assert_eq!(timeline.redo_target(), Some((3, "saved-3".to_owned())));
        assert_eq!(timeline.undo_target(), Some((1, "t0".to_owned())));
        assert_eq!(timeline.current(), Some("saved-1"));
    }

    /// The trees a restore goes through, each with whether it has to ask.
    fn way(
        timeline: &Timeline,
        turn: u64,
        target: &str,
        by_id: bool,
    ) -> Vec<(String, String, bool)> {
        let request = RestoreRequest {
            turn,
            target: target.to_owned(),
            direction: RestoreDirection::Turn,
            by_id,
            rest: false,
        };
        let steps = timeline.steps(&request).into_iter();
        let way = steps.map(|step| {
            let from = step.from.unwrap_or_else(|| "now".to_owned());
            (from, step.to, step.unsure)
        });
        way.collect()
    }

    fn step(from: &str, to: &str, unsure: bool) -> (String, String, bool) {
        (from.to_owned(), to.to_owned(), unsure)
    }

    #[test]
    fn only_what_the_turns_changed_is_taken_back() {
        let mut timeline = Timeline::from_events(&[
            checkpoint(1, Boundary::Start, "t0"),
            checkpoint(1, Boundary::End, "t1"),
            checkpoint(2, Boundary::Start, "t1b"),
            middle(2, "t2a", true),
            checkpoint(2, Boundary::End, "t2"),
        ]);
        let both = [step("t2", "t1b", false), step("t1", "t0", false)];
        assert_eq!(way(&timeline, 1, "t0", false), both);
        // To the middle of the second turn, whose end is there from then on.
        assert_eq!(way(&timeline, 2, "t2a", true), [step("t2", "t2a", false)]);
        timeline.apply(&restored(2, RestoreDirection::Turn, "t2a", "saved"));
        assert_eq!(timeline.undo_target(), Some((2, "t1b".to_owned())));
        assert_eq!(way(&timeline, 2, "t1b", false), [step("t2a", "t1b", false)]);
        // From before it, forward to its middle.
        timeline.apply(&restored(2, RestoreDirection::Turn, "t1b", "saved"));
        assert_eq!(way(&timeline, 2, "t2a", true), [step("t1b", "t2a", false)]);
    }

    /// Nothing says how a turn that was cut off left the files.
    #[test]
    fn what_a_turn_that_was_cut_off_changed_is_asked_about() {
        let mut events = vec![
            checkpoint(1, Boundary::Start, "t0"),
            checkpoint(1, Boundary::End, "t1"),
            SessionEvent::TurnStarted { turn: 2 },
            checkpoint(2, Boundary::Start, "t1b"),
        ];
        let first = step("t1", "t0", false);
        let timeline = Timeline::from_events(&events);
        assert_eq!(
            way(&timeline, 1, "t0", false),
            [step("now", "t1b", true), first.clone()]
        );
        events.push(SessionEvent::TurnStarted { turn: 3 });
        events.push(checkpoint(3, Boundary::Start, "t2"));
        events.push(SessionEvent::TurnFinished { turn: 3 });
        let timeline = Timeline::from_events(&events);
        assert_eq!(
            way(&timeline, 1, "t0", false),
            [step("t2", "t1b", true), first]
        );
    }

    #[test]
    fn a_restore_leaves_what_no_turn_changed_and_asks_about_what_it_cannot_tell() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let shadow = open(&fixture);
        let file = |name: &str| fixture.workspace.join(name);
        let write = |name: &str, text: &str| std::fs::write(file(name), text).expect("file");
        let read = |name: &str| std::fs::read_to_string(file(name)).ok();
        let taken = |turn: u64, boundary: Boundary| {
            let snapshot = shadow.snapshot("s", "taken").expect("snapshot");
            checkpoint(turn, boundary, &snapshot.tree)
        };
        let record: Record = Arc::new(|_| Ok(()));
        let restore = |timeline: &mut Timeline, turn: u64, force: bool| {
            let request = RestoreRequest {
                turn,
                target: timeline.before_turn(turn).expect("start").tree,
                direction: RestoreDirection::Turn,
                by_id: false,
                rest: false,
            };
            {
                let stores = Stores {
                    shadow: &shadow,
                    session: "s",
                    beside: &mut Beside::default(),
                    record: &record,
                };
                restore_to(stores, timeline, &request, force, false).expect("restore")
            }
        };
        let paths = |report: &RestoreReport| match report {
            RestoreReport::Done(files) => {
                (true, files.changes.iter().map(FileChange::line).collect())
            }
            RestoreReport::OutsideChanges(files) => (
                false,
                files.iter().map(FileChange::line).collect::<Vec<_>>(),
            ),
        };

        // Too large for a snapshot before the turn, which made it small.
        write("large.log", &"x\n".repeat(1_100_000));
        write("gone.txt", "mine\n");
        let mut events = vec![taken(1, Boundary::Start)];
        write("large.log", "small\n");
        write("a.txt", "one\n");
        std::fs::remove_file(file("gone.txt")).expect("remove");
        events.push(taken(1, Boundary::End));
        write("own.txt", "own\n");
        let mut timeline = Timeline::from_events(&events);
        let report = restore(&mut timeline, 1, false);
        let expected = vec!["M a.txt +1 -1".to_owned(), "D gone.txt".to_owned()];
        assert_eq!(paths(&report), (true, expected));
        assert_eq!(read("a.txt").as_deref(), Some("a\n"));
        assert_eq!(read("gone.txt").as_deref(), Some("mine\n"));
        assert_eq!(read("large.log").as_deref(), Some("small\n"));
        assert_eq!(read("own.txt").as_deref(), Some("own\n"));
        // It ended with other files than the start of the turn had.
        let left = shadow
            .tree_of(timeline.current().expect("tree"))
            .expect("tree");
        assert_eq!(left, shadow.stage().expect("stage").0);

        // The next turn is cut off, and nothing says what of this is its own.
        events = vec![
            SessionEvent::TurnStarted { turn: 2 },
            taken(2, Boundary::Start),
        ];
        write("a.txt", "two\n");
        write("own.txt", "more\n");
        let mut timeline = Timeline::from_events(&events);
        let report = restore(&mut timeline, 2, false);
        let expected = vec!["M a.txt +1 -1".to_owned(), "M own.txt +1 -1".to_owned()];
        assert_eq!(paths(&report), (false, expected));
        assert_eq!(read("own.txt").as_deref(), Some("more\n"));
        assert!(paths(&restore(&mut timeline, 2, true)).0);
        assert_eq!(read("a.txt").as_deref(), Some("a\n"));
        assert_eq!(read("own.txt").as_deref(), Some("own\n"));
    }

    /// A checkpoint taken before a command in the middle of a turn.
    fn middle(turn: u64, tree: &str, complete: bool) -> SessionEvent {
        SessionEvent::WorkspaceCheckpoint {
            turn,
            boundary: Boundary::End,
            tree: tree.to_owned(),
            commit: format!("commit-{tree}"),
            parent: None,
            skipped: Vec::new(),
            complete,
            before: Some("rm a.txt".to_owned()),
            outside: Vec::new(),
            mixed: false,
            unheld: Vec::new(),
        }
    }

    #[test]
    fn a_checkpoint_in_the_middle_of_a_turn_leaves_its_start_and_its_end() {
        let mut timeline =
            Timeline::from_events(&[checkpoint(1, Boundary::Start, "t0"), middle(1, "t1", true)]);
        assert_eq!(timeline.before_turn(1).expect("start").tree, "t0");
        assert_eq!(timeline.current(), Some("t1"));
        assert_eq!(timeline.undo_target(), None, "the turn is not over");
        // Back where it started, so there is nothing to undo.
        timeline.apply(&checkpoint(1, Boundary::End, "t0"));
        assert_eq!(timeline.undo_target(), None);
        // A turn whose start repeated the last checkpoint recorded none.
        timeline.apply(&middle(2, "t2", true));
        timeline.apply(&checkpoint(2, Boundary::End, "t3"));
        assert_eq!(timeline.undo_target(), Some((2, "t0".to_owned())));

        // Without one from before the turn it is the start, unless something
        // had changed by then.
        for complete in [true, false] {
            let timeline = Timeline::from_events(&[middle(1, "t1", complete)]);
            let start = timeline.before_turn(1).expect("start");
            assert_eq!((start.tree.as_str(), start.complete), ("t1", complete));
        }
    }

    #[test]
    fn the_end_of_a_turn_is_recorded_after_a_checkpoint_in_its_middle() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let (checkpoints, id) = worker(&fixture, Duration::ZERO);
        checkpoints.turn_started(1);
        std::fs::write(
            fixture.workspace.join("new.txt"),
            "x
",
        )
        .expect("file");
        let wait = Duration::from_secs(60);
        assert!(checkpoints.wait_idle(wait));
        let hold = |file: &str| checkpoints.hold(1, &[file.to_owned()], "rm x", false, None, wait);
        std::fs::write(
            fixture.workspace.join("new.txt"),
            "changed
",
        )
        .expect("file");
        assert_eq!(hold("a.txt"), Ok(Held::AtStart));
        assert!(matches!(hold("new.txt"), Ok(Held::Now(_))));
        assert!(hold("missing.txt").is_err());
        checkpoints.turn_finished(1, None);
        assert!(checkpoints.wait_idle(wait));
        assert_eq!(checkpoints.timeline().undo_target().expect("a change").0, 1);
        drop(checkpoints);
        let last = recorded(&fixture, &id).pop().expect("events");
        assert!(
            matches!(last, SessionEvent::WorkspaceCheckpoint { before: None, .. }),
            "{last:?}"
        );
    }

    #[test]
    fn a_new_change_clears_redo() {
        let mut timeline = Timeline::from_events(&[
            checkpoint(1, Boundary::Start, "t0"),
            checkpoint(1, Boundary::End, "t1"),
            restored(1, RestoreDirection::Undo, "t0", "saved-1"),
        ]);
        assert!(timeline.redo_target().is_some());
        // A turn that changes nothing keeps the redo target.
        timeline.apply(&checkpoint(2, Boundary::Start, "t0"));
        assert!(timeline.redo_target().is_some());
        timeline.apply(&checkpoint(3, Boundary::End, "t4"));
        assert_eq!(timeline.redo_target(), None);
        assert_eq!(timeline.undo_target(), Some((3, "t0".to_owned())));
    }

    /// The workspace checkpoints a session log holds, in order.
    fn recorded(fixture: &Fixture, id: &rune_core::id::SessionId) -> Vec<SessionEvent> {
        rune_session::store::load_read_only(&fixture.paths.session_dir(id))
            .expect("log")
            .events
            .into_iter()
            .map(|frame| frame.event)
            .filter(|event| matches!(event, SessionEvent::WorkspaceCheckpoint { .. }))
            .collect()
    }

    /// Records checkpoints into a new interactive session log.
    fn recorder_sink(fixture: &Fixture, id: &rune_core::id::SessionId) -> Record {
        let recorder =
            Mutex::new(crate::session_log::Recorder::create(&fixture.paths, id).expect("recorder"));
        Arc::new(move |event| {
            recorder
                .lock()
                .expect("recorder")
                .workspace_checkpoint(event)
        })
    }

    fn worker(fixture: &Fixture, delay: Duration) -> (Checkpoints, rune_core::id::SessionId) {
        let id = rune_core::id::SessionId::generate();
        let notify: Notify = Arc::new(|line| panic!("unexpected notice: {line}"));
        let checkpoints = Checkpoints::start_with_delay(
            open(fixture),
            id.as_str().to_owned(),
            recorder_sink(fixture, &id),
            notify,
            delay,
        );
        (checkpoints, id)
    }

    #[test]
    fn identical_trees_record_one_checkpoint() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let (checkpoints, id) = worker(&fixture, Duration::ZERO);
        checkpoints.turn_started(1);
        assert!(checkpoints.wait_for_start(Duration::from_secs(30)));
        checkpoints.turn_finished(1, None);
        checkpoints.turn_started(2);
        assert!(checkpoints.wait_for_start(Duration::from_secs(30)));
        std::fs::write(fixture.workspace.join("a.txt"), "changed\n").expect("edit");
        checkpoints.turn_finished(2, None);
        let latest = loop {
            let latest = checkpoints.latest().expect("a checkpoint");
            if latest.turn == 2 {
                break latest;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(latest.boundary, Boundary::End);
        drop(checkpoints);
        let events = recorded(&fixture, &id);
        let shape: Vec<(u64, Boundary, bool)> = events
            .iter()
            .map(|event| match event {
                SessionEvent::WorkspaceCheckpoint {
                    turn,
                    boundary,
                    complete,
                    ..
                } => (*turn, *boundary, *complete),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(
            shape,
            vec![(1, Boundary::Start, true), (2, Boundary::End, true)]
        );
        let SessionEvent::WorkspaceCheckpoint { commit, .. } = &events[0] else {
            unreachable!()
        };
        let SessionEvent::WorkspaceCheckpoint { parent, .. } = &events[1] else {
            unreachable!()
        };
        assert_eq!(parent.as_deref(), Some(commit.as_str()));
    }

    #[test]
    fn a_slow_start_snapshot_is_marked_incomplete() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let (checkpoints, id) = worker(&fixture, Duration::from_millis(500));
        checkpoints.turn_started(1);
        let started = Instant::now();
        assert!(!checkpoints.wait_for_start(Duration::from_millis(50)));
        // Something that can change any file does not wait any longer.
        checkpoints.keep_originals(&fixture.workspace, None, &|_| {});
        assert!(started.elapsed() < Duration::from_millis(450));
        drop(checkpoints);
        let events = recorded(&fixture, &id);
        assert!(
            matches!(
                events.as_slice(),
                [SessionEvent::WorkspaceCheckpoint {
                    turn: 1,
                    boundary: Boundary::Start,
                    complete: false,
                    ..
                }]
            ),
            "{events:?}"
        );
    }

    /// In a very large project the first turn can be over before its snapshot is there.
    #[test]
    fn what_file_tools_change_before_the_first_snapshot_can_be_undone() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let file = |name: &str| fixture.workspace.join(name);
        let write = |name: &str, text: &str| std::fs::write(file(name), text).expect("file");
        write("gone.txt", "was here\n");
        write(".gitignore", "ignored.txt\n");
        write("ignored.txt", "nobody's\n");
        let (checkpoints, _) = worker(&fixture, Duration::from_millis(500));
        let keep = |names: &[&str]| {
            let names = names.iter().map(|name| (*name).to_owned()).collect();
            checkpoints.keep_originals(&fixture.workspace, Some(names), &|line| panic!("{line}"));
        };
        checkpoints.turn_started(1);
        keep(&["a.txt", "new.txt"]);
        write("a.txt", "one\n");
        write("new.txt", "new\n");
        keep(&["a.txt", "gone.txt", "ignored.txt"]);
        write("a.txt", "two\n");
        std::fs::remove_file(file("gone.txt")).expect("remove");
        write("ignored.txt", "changed\n");
        checkpoints.turn_finished(1, None);

        let (lines, _) = undo_or_redo(&checkpoints, RestoreAsk::Undo, false);
        let expected = [
            "restored the workspace to before turn 1",
            "restored a.txt +1 -1",
            "restored gone.txt +1 -0",
            "deleted new.txt",
        ];
        assert_eq!(lines, expected);
        let read = |name: &str| std::fs::read_to_string(file(name)).ok();
        assert_eq!(read("a.txt").as_deref(), Some("a\n"));
        assert_eq!(read("gone.txt").as_deref(), Some("was here\n"));
        assert_eq!(read("new.txt"), None);
        assert_eq!(read("ignored.txt").as_deref(), Some("changed\n"));
        let (lines, _) = undo_or_redo(&checkpoints, RestoreAsk::Redo, false);
        assert_eq!(lines[0], "restored the workspace to after turn 1");
        assert_eq!(read("a.txt").as_deref(), Some("two\n"));
    }

    /// It was taken for a file that was not there, and going back removed it.
    #[test]
    fn a_file_nobody_could_read_before_the_first_snapshot_is_left_alone() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let theirs = fixture.workspace.join("a.txt");
        let (checkpoints, _) = worker(&fixture, Duration::from_millis(500));
        checkpoints.turn_started(1);
        let Some(closed) = crate::session::test_support::Unreadable::new(&theirs) else {
            return;
        };
        let change = Change::of(vec!["a.txt".to_owned(), "new.txt".to_owned()]);
        checkpoints.before_change(false, &fixture.workspace, change, &|line| panic!("{line}"));
        drop(closed);
        std::fs::write(
            fixture.workspace.join("new.txt"),
            "new
",
        )
        .expect("file");
        checkpoints.turn_finished(1, None);
        let (lines, _) = undo_or_redo(&checkpoints, RestoreAsk::Undo, false);
        let expected = ["restored the workspace to before turn 1", "deleted new.txt"];
        assert_eq!(lines, expected);
        assert_eq!(
            std::fs::read_to_string(&theirs).expect("there"),
            "a
"
        );
    }

    #[test]
    fn a_turn_that_did_not_wait_long_enough_is_not_said_to_have_changed_nothing() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let (checkpoints, _) = worker(&fixture, Duration::from_millis(500));
        let said = std::cell::RefCell::new(Vec::new());
        let wait = |most| {
            checkpoints.wait_saying(Duration::from_millis(50), most, &|line| {
                said.borrow_mut().push(line);
            });
        };
        checkpoints.turn_started(1);
        wait(Duration::from_millis(100));
        assert_eq!(said.borrow().len(), 2, "{said:?}");
        let any = |files| {
            checkpoints.keep_originals(&fixture.workspace, files, &|line| {
                said.borrow_mut().push(line);
            });
        };
        any(Some(vec!["a.txt".to_owned()]));
        assert_eq!(said.borrow().len(), 2, "{said:?}");
        any(None);
        any(None);
        assert_eq!(said.borrow().len(), 3, "{said:?}");
        // The snapshot is taken after this, and finds it as if it had always been so.
        std::fs::write(fixture.workspace.join("a.txt"), "changed\n").expect("edit");
        checkpoints.turn_finished(1, None);
        let (lines, _) = undo_or_redo(&checkpoints, RestoreAsk::Undo, false);
        assert!(lines[0].contains("turn 1 changed cannot"), "{lines:?}");
        // One that is waited for says so once, and can be undone.
        said.take();
        checkpoints.turn_started(2);
        wait(Duration::from_secs(30));
        assert_eq!(said.borrow().len(), 1, "{said:?}");
        std::fs::write(fixture.workspace.join("a.txt"), "again\n").expect("edit");
        checkpoints.turn_finished(2, None);
        let (lines, _) = undo_or_redo(&checkpoints, RestoreAsk::Undo, false);
        assert!(lines[0].contains("before turn 2"), "{lines:?}");
        let (lines, _) = undo_or_redo(&checkpoints, RestoreAsk::Undo, false);
        assert!(lines[0].contains("turn 1 changed cannot"), "{lines:?}");
    }

    /// A turn of file tools that change `files` to `after\n`, or remove them.
    fn turn_over(checkpoints: &Checkpoints, workspace: &Utf8Path, turn: u64, files: &[&str]) {
        checkpoints.turn_started(turn);
        assert!(checkpoints.wait_for_start(Duration::from_secs(60)));
        let files: Vec<String> = files.iter().map(|file| (*file).to_owned()).collect();
        let change = Change::of(files.clone());
        checkpoints.before_change(false, workspace, change, &|line| panic!("{line}"));
        for file in &files {
            std::fs::write(workspace.join(file), "after\n").expect("write");
        }
        let own = Own {
            files: files.iter().map(|file| file.to_lowercase()).collect(),
            ..Own::default()
        };
        checkpoints.turn_finished(turn, Some(own));
        assert!(checkpoints.wait_idle(Duration::from_secs(60)));
    }

    /// Goes on with a session as a later run does.
    fn reopened(fixture: &Fixture, id: &rune_core::id::SessionId) -> Checkpoints {
        let recorder =
            Mutex::new(crate::session_log::Recorder::open(&fixture.paths, id).expect("recorder"));
        let checkpoints = Checkpoints::start(
            open(fixture),
            id.as_str().to_owned(),
            Arc::new(move |event| recorder.lock().expect("lock").workspace_checkpoint(event)),
            Arc::new(|line| panic!("unexpected notice: {line}")),
        );
        assert_eq!(checkpoints.follow_log(&fixture.paths, id, false), None);
        checkpoints
    }

    /// A project with a file of each kind that no checkpoint holds.
    fn unheld_files(fixture: &Fixture) -> [(&'static str, String); 3] {
        let nested = fixture.workspace.join("api");
        std::fs::create_dir(&nested).expect("folder");
        real_git(&nested, &["init", "-q"]);
        std::fs::write(nested.join("lib.py"), "x = 1\n").expect("file");
        real_git(&nested, &["add", "-A"]);
        real_git(&nested, &["commit", "-qm", "inner"]);
        let files = [
            ("api/lib.py", "my own work\n".to_owned()),
            ("data.sql", "insert 1;\n".repeat(300_000)),
            ("settings.local.json", "mine\n".to_owned()),
        ];
        let write = |name: &str, text: &str| {
            std::fs::write(fixture.workspace.join(name), text).expect("file");
        };
        write(".gitignore", "settings.local.json\n*.out\n.env.local\n");
        for (name, text) in &files {
            write(name, text);
        }
        files
    }

    #[test]
    fn undo_puts_back_files_that_no_checkpoint_holds() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let before = unheld_files(&fixture);
        let (checkpoints, id) = worker(&fixture, Duration::ZERO);
        let read = |name: &str| std::fs::read_to_string(fixture.workspace.join(name)).ok();
        let names = [
            "a.txt",
            "api/lib.py",
            "data.sql",
            "settings.local.json",
            "new.out",
        ];
        turn_over(&checkpoints, &fixture.workspace, 1, &names);
        let is_back = |lines: &[String]| {
            assert_eq!(lines[0], "restored the workspace to before turn 1");
            assert_eq!(lines.len(), 6, "{lines:?}");
            for line in ["restored settings.local.json +1 -1", "deleted new.out"] {
                assert!(lines.iter().any(|found| found == line), "{lines:?}");
            }
            for (name, text) in &before {
                assert!(read(name).as_ref() == Some(text), "{name}: {lines:?}");
            }
            assert_eq!(read("a.txt").as_deref(), Some("a\n"));
            assert_eq!(read("new.out"), None);
        };
        let (lines, told) = undo_or_redo(&checkpoints, RestoreAsk::Undo, false);
        is_back(&lines);
        assert_eq!(
            told.as_deref(),
            Some("Files were restored to their state before turn 1.")
        );
        let (lines, _) = undo_or_redo(&checkpoints, RestoreAsk::Redo, false);
        assert_eq!(
            lines[0], "restored the workspace to after turn 1",
            "{lines:?}"
        );
        for name in names {
            assert_eq!(read(name).as_deref(), Some("after\n"), "{lines:?}");
        }
        drop(checkpoints);
        // A later run finds them too, and what it takes back comes again after another.
        let checkpoints = reopened(&fixture, &id);
        let (lines, _) = undo_or_redo(&checkpoints, RestoreAsk::Undo, true);
        assert!(
            lines.iter().any(|line| line == "delete new.out"),
            "{lines:?}"
        );
        assert_eq!(read("new.out").as_deref(), Some("after\n"));
        is_back(&undo_or_redo(&checkpoints, RestoreAsk::Undo, false).0);
        drop(checkpoints);
        let checkpoints = reopened(&fixture, &id);
        let (lines, _) = undo_or_redo(&checkpoints, RestoreAsk::Undo, false);
        assert_eq!(
            lines,
            ["nothing to undo: each turn that changed files is taken back"]
        );
        undo_or_redo(&checkpoints, RestoreAsk::Redo, false);
        for name in names {
            assert_eq!(read(name).as_deref(), Some("after\n"));
        }
    }

    /// The turn that changed nothing else was not even known to have changed something.
    #[test]
    fn undo_goes_turn_by_turn_through_an_ignored_file_and_asks_where_it_changed_since() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        unheld_files(&fixture);
        let file = "settings.local.json";
        let path = fixture.workspace.join(file);
        let (checkpoints, _) = worker(&fixture, Duration::ZERO);
        turn_over(&checkpoints, &fixture.workspace, 1, &[file]);
        std::fs::write(&path, "mine again\n").expect("write");
        turn_over(&checkpoints, &fixture.workspace, 2, &[file]);
        let undo = |ask| undo_or_redo(&checkpoints, ask, false).0;
        let read = || std::fs::read_to_string(&path).expect("read");
        assert_eq!(
            undo(RestoreAsk::Undo)[0],
            "restored the workspace to before turn 2"
        );
        assert_eq!(read(), "mine again\n");
        let lines = undo(RestoreAsk::Undo);
        assert_eq!(
            lines[..2],
            [OUTSIDE_CHANGES, "M settings.local.json"],
            "{lines:?}"
        );
        assert_eq!(read(), "mine again\n");
        assert_eq!(
            undo(RestoreAsk::UndoConfirm)[0],
            "restored the workspace to before turn 1"
        );
        assert_eq!(read(), "mine\n");
        undo(RestoreAsk::Redo);
        assert_eq!(read(), "mine again\n");
        undo(RestoreAsk::Redo);
        assert_eq!(read(), "after\n");
    }

    /// The turn counted as taken back, and nothing but `/redo` and `/undo` helped.
    #[test]
    fn an_undo_that_could_not_write_a_file_is_finished_by_the_next() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        unheld_files(&fixture);
        std::fs::create_dir(fixture.workspace.join("own")).expect("folder");
        let ignored = "own/settings.local.json";
        let path = fixture.workspace.join(ignored);
        std::fs::write(&path, "mine\n").expect("file");
        let (checkpoints, id) = worker(&fixture, Duration::ZERO);
        let files = ["a.txt", ignored];
        turn_over(&checkpoints, &fixture.workspace, 1, &["new.out"]);
        turn_over(&checkpoints, &fixture.workspace, 2, &files);
        let read = |name: &str| std::fs::read_to_string(fixture.workspace.join(name)).ok();
        let undo = |checkpoints: &Checkpoints, ask| undo_or_redo(checkpoints, ask, false);
        // One that cannot even be read is not said to have changed.
        if let Some(closed) = crate::session::test_support::Unreadable::new(&path) {
            for heading in ["restored 1 of 2 files", "restored 0 of 1 file"] {
                let (lines, _) = undo(&checkpoints, RestoreAsk::Undo);
                assert!(lines[0].starts_with(heading), "{lines:?}");
            }
            drop(closed);
            let (lines, _) = undo(&checkpoints, RestoreAsk::Undo);
            assert_eq!(
                lines[0], "restored the workspace to before turn 2",
                "{lines:?}"
            );
            undo(&checkpoints, RestoreAsk::Redo);
            assert_eq!(
                read(ignored).as_deref(),
                Some(
                    "after
"
                )
            );
        }
        let Some(stuck) = crate::session::test_support::Stuck::new(&path) else {
            return;
        };
        let (lines, told) = undo(&checkpoints, RestoreAsk::Undo);
        assert_eq!(
            lines[0], "restored 1 of 2 files to before turn 2",
            "{lines:?}"
        );
        assert_eq!(lines[1], "restored a.txt +1 -1");
        assert!(
            lines[2].starts_with(&format!("not restored: {ignored} (")),
            "{lines:?}"
        );
        assert!(!lines[2].contains("os error"), "{lines:?}");
        assert_eq!(lines[3], "/undo again does the rest once that is solved");
        assert!(told.expect("told").contains(ignored));
        // Still not: it is said again, and no other turn is taken back in its place.
        let (lines, told) = undo(&checkpoints, RestoreAsk::Undo);
        assert_eq!(
            lines[0], "restored 0 of 1 file to before turn 2",
            "{lines:?}"
        );
        assert_eq!(
            lines[2],
            "/undo tries again; /undo confirm goes on without it"
        );
        assert_eq!((told, read("new.out").as_deref()), (None, Some("after\n")));
        drop(checkpoints);
        drop(stuck);

        // A later run knows of it too.
        let checkpoints = reopened(&fixture, &id);
        let (lines, _) = undo(&checkpoints, RestoreAsk::Undo);
        assert_eq!(
            lines[0], "restored the workspace to before turn 2",
            "{lines:?}"
        );
        assert_eq!(lines[1..], [format!("restored {ignored} +1 -1")]);
        assert_eq!(read(ignored).as_deref(), Some("mine\n"));
        assert_eq!(read("new.out").as_deref(), Some("after\n"));
        let stuck = crate::session::test_support::Stuck::new(&path).expect("again");
        let (lines, _) = undo(&checkpoints, RestoreAsk::Redo);
        assert_eq!(
            lines[0], "restored 1 of 2 files to after turn 2",
            "{lines:?}"
        );
        drop(stuck);
        let (lines, _) = undo(&checkpoints, RestoreAsk::Redo);
        assert_eq!(
            lines[0], "restored the workspace to after turn 2",
            "{lines:?}"
        );
        for name in files {
            assert_eq!(read(name).as_deref(), Some("after\n"));
        }

        // It is left alone once its owner has changed it, and one can go on without it.
        let stuck = crate::session::test_support::Stuck::new(&path).expect("again");
        undo(&checkpoints, RestoreAsk::Undo);
        let (lines, _) = undo(&checkpoints, RestoreAsk::UndoConfirm);
        assert_eq!(
            lines[0], "restored 1 of 2 files to before turn 1",
            "{lines:?}"
        );
        assert_eq!(read("new.out"), None);
        drop(stuck);
        std::fs::write(&path, "mine again\n").expect("file");
        let (lines, _) = undo(&checkpoints, RestoreAsk::Undo);
        assert_eq!(
            lines,
            ["nothing to undo: each turn that changed files is taken back"]
        );
        assert_eq!(read(ignored).as_deref(), Some("mine again\n"));
    }

    /// What could be a secret is not written down, so a later run can only say so.
    #[test]
    fn a_file_that_cannot_come_back_is_named_and_the_workspace_is_not_called_restored() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        unheld_files(&fixture);
        let secret = fixture.workspace.join(".env.local");
        std::fs::write(&secret, "KEY=its-own\n").expect("file");
        let (checkpoints, id) = worker(&fixture, Duration::ZERO);
        turn_over(
            &checkpoints,
            &fixture.workspace,
            1,
            &["a.txt", ".env.local"],
        );
        undo_or_redo(&checkpoints, RestoreAsk::Undo, false);
        let read = || std::fs::read_to_string(&secret).expect("read");
        assert_eq!(read(), "KEY=its-own\n");
        undo_or_redo(&checkpoints, RestoreAsk::Redo, false);
        assert_eq!(read(), "after\n");
        drop(checkpoints);
        let kept = fixture.paths.session_dir(&id).join(crate::beside::FOLDER);
        let kept: Vec<_> = std::fs::read_dir(kept.join("1")).expect("folder").collect();
        assert_eq!(kept.len(), 1, "only the index: {kept:?}");

        let checkpoints = reopened(&fixture, &id);
        let (lines, _) = undo_or_redo(&checkpoints, RestoreAsk::Undo, true);
        let why = "it may hold a secret, so it was kept only until Rune was closed";
        assert_eq!(lines[2], format!("stays as it is: .env.local ({why})"));
        let (lines, told) = undo_or_redo(&checkpoints, RestoreAsk::Undo, false);
        let expected = [
            "restored 1 of 2 files to before turn 1".to_owned(),
            "restored a.txt +1 -1".to_owned(),
            format!("not restored: .env.local ({why})"),
        ];
        assert_eq!(lines, expected);
        let told = told.expect("the model is told");
        assert!(
            told.contains("Not restored, and still as they were: `.env.local`"),
            "{told}"
        );
        assert_eq!(read(), "after\n");
    }

    /// A command that ran at once could remove one before anybody knew it was there.
    #[test]
    fn a_turn_goes_on_only_once_the_large_files_are_noted() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let (checkpoints, _) = worker(&fixture, Duration::ZERO);
        checkpoints.turn_started(1);
        let nobody_can_note = checkpoints.shared.beside();
        assert!(!checkpoints.wait_for_start(Duration::from_millis(1_500)));
        drop(nobody_can_note);
        assert!(checkpoints.wait_for_start(Duration::from_secs(60)));
    }

    #[test]
    fn a_large_file_a_command_removed_is_named_and_so_is_a_repository_it_moved() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        unheld_files(&fixture);
        let (checkpoints, _) = worker(&fixture, Duration::ZERO);
        let command = |turn: u64, work: &dyn Fn()| {
            checkpoints.turn_started(turn);
            assert!(checkpoints.wait_for_start(Duration::from_secs(60)));
            let change = Change::unknown(None);
            checkpoints.before_change(false, &fixture.workspace, change, &|line| panic!("{line}"));
            work();
            checkpoints.turn_finished(turn, None);
        };
        command(1, &|| {
            real_git(&fixture.workspace.join("api"), &["commit", "-aqm", "two"]);
        });
        command(2, &|| {
            std::fs::remove_file(fixture.workspace.join("data.sql")).expect("removed");
        });
        let (lines, _) = undo_or_redo(&checkpoints, RestoreAsk::Undo, false);
        let expected = [
            "restored 0 of 1 file to before turn 2",
            "not restored: data.sql (it is over 2 MiB)",
        ];
        assert_eq!(lines, expected);
        let (lines, _) = undo_or_redo(&checkpoints, RestoreAsk::Undo, false);
        // What is still not back is said again.
        let expected = [
            "restored 0 of 2 files to before turn 1",
            "not restored: api (a repository of its own)",
            "not restored: data.sql (it is over 2 MiB)",
        ];
        assert_eq!(lines, expected);
    }

    #[test]
    fn a_command_is_looked_at_and_a_file_tool_names_its_files() {
        let fixture = fixture();
        let context = rune_tools::contract::ExecutionContext::new(fixture.workspace.clone());
        let change =
            |name: &str, arguments: serde_json::Value| changes_of(&context, &[], name, &arguments);
        std::fs::write(fixture.workspace.join("data.csv"), "1,2\n").expect("file");
        let line = serde_json::json!({ "action": "run", "command": "rm data.csv" });
        let runs = Some(("rm data.csv".to_owned(), None));
        assert_eq!(change("shell", line), Change::unknown(runs));
        let line = serde_json::json!({ "action": "run", "command": "git status" });
        assert_eq!(change("shell", line), Change::default());
        let edit = serde_json::json!({ "path": "a.txt" });
        assert_eq!(change("edit_file", edit).files, ["a.txt"]);
    }

    #[test]
    fn a_file_in_another_repository_is_not_said_to_be_ignored() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        unheld_files(&fixture);
        let (checkpoints, _) = worker(&fixture, Duration::ZERO);
        checkpoints.turn_started(1);
        let hold = |file: &str| {
            let files = [file.to_owned()];
            checkpoints.hold(1, &files, "rm", false, None, Duration::from_secs(60))
        };
        assert_eq!(
            hold("api/lib.py").expect_err("not held"),
            "`api/lib.py` is in the repository `api`, which no checkpoint holds"
        );
        assert_eq!(
            hold("settings.local.json").expect_err("not held"),
            "git ignores `settings.local.json`, so no checkpoint holds it"
        );
    }

    /// `/new` stood still until the whole project was stored for a session that had not
    /// begun.
    #[test]
    fn only_the_snapshots_of_turns_are_waited_for() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let (checkpoints, _) = worker(&fixture, Duration::ZERO);
        let store = checkpoints.shadow.lock().expect("store");
        checkpoints.prepare();
        let asked = Instant::now();
        checkpoints.settle();
        assert!(checkpoints.still_writing(false).is_none());
        // Nor by an undo that has nothing to take back.
        assert!(checkpoints.still_writing(true).is_none());
        let (lines, _) = undo_or_redo(&checkpoints, RestoreAsk::Undo, false);
        assert_eq!(
            lines,
            ["nothing to undo: no turn in this session changed files"]
        );
        // Nor by whoever takes up another session.
        let other = rune_core::id::SessionId::generate();
        assert_eq!(checkpoints.follow_log(&fixture.paths, &other, false), None);
        assert!(asked.elapsed() < RESTORE_WAIT);
        checkpoints.turn_started(1);
        let writing = checkpoints.still_writing(false).expect("a turn has begun");
        assert!(!writing.is_finished());
        drop(store);
        writing.join().expect("written");
        assert!(checkpoints.still_writing(false).is_none());
    }

    /// Nothing was said of what such a turn had changed, or that it was changed by the user
    /// was not known.
    #[test]
    fn a_turn_whose_snapshot_failed_is_not_taken_for_one_that_changed_nothing() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let shadow = open(&fixture);
        let store = shadow.git_dir().to_owned();
        let away = store.with_file_name("away");
        let id = rune_core::id::SessionId::generate();
        let record = recorder_sink(&fixture, &id);
        let checkpoints =
            Checkpoints::start(shadow, id.as_str().to_owned(), record, Arc::new(|_| {}));
        let path = fixture.workspace.join("a.txt");
        let wait = || assert!(checkpoints.wait_idle(Duration::from_secs(60)));
        checkpoints.turn_started(1);
        wait();
        std::fs::write(&path, "changed\n").expect("file");
        std::fs::rename(&store, &away).expect("no store");
        checkpoints.turn_finished(1, None);
        wait();
        let _ = std::fs::remove_dir_all(&store);
        std::fs::rename(&away, &store).expect("the store again");
        let undo = |ask| undo_or_redo(&checkpoints, ask, false).0;
        // Who changed the file nobody can tell any more.
        let lines = undo(RestoreAsk::Undo);
        assert_eq!(lines[..2], [OUTSIDE_CHANGES, "M a.txt +1 -1"], "{lines:?}");
        let lines = undo(RestoreAsk::UndoConfirm);
        assert_eq!(lines[1], "restored a.txt +1 -1", "{lines:?}");

        // Where the first one failed, what was there before is not taken for the turn's.
        std::fs::write(&path, "mine\n").expect("file");
        std::fs::rename(&store, &away).expect("no store");
        checkpoints.turn_started(2);
        wait();
        let _ = std::fs::remove_dir_all(&store);
        std::fs::rename(&away, &store).expect("the store again");
        std::fs::write(fixture.workspace.join("new.txt"), "x\n").expect("file");
        checkpoints.turn_finished(2, None);
        wait();
        let lines = undo(RestoreAsk::UndoConfirm);
        assert!(
            lines[0].contains("what turn 2 changed cannot be taken back"),
            "{lines:?}"
        );
        assert_eq!(std::fs::read_to_string(&path).expect("there"), "mine\n");
    }

    #[test]
    fn a_failed_snapshot_is_reported_once() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let shadow = open(&fixture);
        std::fs::remove_dir_all(shadow.git_dir()).expect("remove shadow");
        let id = rune_core::id::SessionId::generate();
        let record = recorder_sink(&fixture, &id);
        let notices = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&notices);
        let notify: Notify = Arc::new(move |line| sink.lock().expect("notices").push(line));
        let checkpoints = Checkpoints::start(shadow, id.as_str().to_owned(), record, notify);
        checkpoints.turn_started(1);
        assert!(checkpoints.wait_for_start(Duration::from_secs(30)));
        checkpoints.turn_finished(1, None);
        drop(checkpoints);
        let notices = notices.lock().expect("notices");
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(
            notices[0].starts_with("checkpoint failed: git "),
            "{notices:?}"
        );
        assert!(recorded(&fixture, &id).is_empty());
    }

    #[test]
    fn a_store_is_filled_before_a_turn_asks_and_nobody_waits_for_it_to_leave() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let shadow = open(&fixture);
        let index = shadow.git_dir().join("rune-index");
        let events = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&events);
        let checkpoints = Checkpoints::start(
            shadow,
            "s1".to_owned(),
            Arc::new(move |event| {
                recorded.lock().expect("events").push(event);
                Ok(())
            }),
            Arc::new(|_| {}),
        );
        checkpoints.prepare();
        assert!(checkpoints.wait_idle(Duration::from_secs(60)));
        assert!(index.exists());
        assert!(events.lock().expect("events").is_empty());
        assert_eq!(checkpoints.timeline().current(), None);
        // With the store held by someone else, the next one cannot finish.
        let held = rune_core::paths::lock_private(&index.with_file_name("rune-lock"))
            .expect("the store's lock");
        checkpoints.prepare();
        drop(checkpoints);
        drop(held);
    }
}

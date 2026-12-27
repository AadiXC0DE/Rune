//! What files held that no checkpoint holds, so that undo can put them back too.
//!
//! Git ignores some files, others are in a repository of their own, larger than a
//! snapshot takes, or outside the project. What a call names is kept before the call
//! changes it: in the folder of the session, so that a later run finds it, or only in
//! memory where it may be a secret. At the end of the turn what the checkpoints hold is
//! let go again, and the rest is put back by the same undo.

use std::collections::HashSet;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::time::UNIX_EPOCH;

use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use rune_core::error::Result;
use rune_core::paths::{display_path, is_absent, mode_of, plain_reason, put_in_place};
use rune_core::{SortedMap, SortedSet};
use rune_session::shadow::{ChangeKind, FileChange};
use rune_term::diff::{self, Op};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::checkpoint::{Was, spelled};

/// The folder in that of a session.
pub const FOLDER: &str = "beside";
/// Most bytes kept of the files of one turn, and most read to tell whether one changed.
const MOST_OF_A_TURN: u64 = 64 * 1024 * 1024;
/// Most bytes kept of all turns. Beyond it the oldest go.
const MOST: u64 = 256 * 1024 * 1024;
/// Most files kept of one turn.
pub const MOST_FILES: usize = 5_000;
/// Most files written down one by one. More of them share one file, which takes a
/// hundredth of the time.
const FEW: usize = 20;
/// Largest file whose changed lines are counted.
const COUNTED: usize = 1024 * 1024;
/// What is there and is no file, such as a folder.
const NOT_A_FILE: &str = "other";
/// What nobody looked at, which is not to say that nothing was there. As it has a space,
/// it is compared with the size and time of a file alone.
const UNKNOWN: &str = "not known";
/// Before where a link leads, which is all it holds.
const LINK: &str = "link ";
/// Before how many names a folder has, of which nothing else is known.
const FOLDER_OF: &str = "folder ";
/// Before the name of a file of which only the case of that name is told.
const NAMED: &str = "named ";
/// Why nothing was kept of a file that was not there before.
pub const NEW_AND_LARGE: &str = "it is new and over 2 MiB";
/// Why a file is gone that was not written down.
const SECRET: &str = "it may hold a secret, so it was kept only until Rune was closed";

/// What a file held at one moment.
#[derive(Clone, Debug, Default)]
struct Content {
    /// Tells one state of the file from another: a hash of what it held, and its size
    /// and time where that is too much to read. Empty for a file that was not there.
    state: String,
    /// How many bytes it had.
    size: u64,
    /// Who may read and change it, by the bits Unix has for that.
    mode: Option<u32>,
    /// The copy in the folder of the turn, where there is one: a file, or where it
    /// begins in one that has several, after a colon.
    copy: Option<String>,
    /// What is held in memory alone.
    bytes: Option<Vec<u8>>,
    /// Why it could not be read just now, for a file that could not.
    unread: Option<String>,
}

impl Content {
    /// The file as it is, read when it has at most `most` bytes.
    fn of(path: &Utf8Path, most: u64) -> Self {
        let bare = |state: String, size| Self {
            state,
            size,
            ..Self::default()
        };
        let meta = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(error) if is_absent(&error) => return Self::default(),
            Err(_) => return bare(UNKNOWN.to_owned(), 0),
        };
        let state = |state| Self {
            mode: Some(mode_of(&meta)),
            ..bare(state, meta.len())
        };
        if meta.is_symlink() {
            let to = path.read_link_utf8();
            return state(to.map_or_else(|_| UNKNOWN.to_owned(), |to| format!("{LINK}{to}")));
        }
        if !meta.is_file() {
            return state(NOT_A_FILE.to_owned());
        }
        if meta.len() > most.min(MOST_OF_A_TURN) {
            return state(size_and_time(&meta));
        }
        std::fs::read(path).map_or_else(
            |error| Self {
                unread: Some(plain_reason(&error)),
                ..state(size_and_time(&meta))
            },
            |bytes| {
                let state = state(hash(&bytes));
                Self {
                    bytes: Some(bytes),
                    ..state
                }
            },
        )
    }

    /// The state of `file`, to be compared with `state`, which may tell it by its size and
    /// time. A name that ends with a slash is a folder.
    fn state_of(workspace: &Utf8Path, file: &str, state: &str) -> String {
        let path = place(workspace, file);
        if state.starts_with(NAMED) {
            return format!("{NAMED}{}", spelled(&path).file_name().unwrap_or_default());
        }
        if file.ends_with('/') {
            return match std::fs::read_dir(&path) {
                Ok(names) => format!("{FOLDER_OF}{}", names.count()),
                Err(error) if is_absent(&error) => String::new(),
                Err(_) => UNKNOWN.to_owned(),
            };
        }
        let by_size = state.contains(' ');
        Self::of(&path, if by_size { 0 } else { u64::MAX }).state
    }

    /// Where it led, for a link.
    fn link(&self) -> Option<&str> {
        self.state.strip_prefix(LINK)
    }

    const fn is_absent(&self) -> bool {
        self.state.is_empty()
    }
}

fn hash(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        })
}

fn size_and_time(meta: &std::fs::Metadata) -> String {
    let changed = meta.modified().ok();
    let changed = changed.and_then(|time| time.duration_since(UNIX_EPOCH).ok());
    format!("{} {}", meta.len(), changed.unwrap_or_default().as_nanos())
}

/// A file a turn changed, as it was before.
#[derive(Clone, Debug, Default)]
struct Kept {
    /// From the project on with `/` between its parts, or absolute for one elsewhere.
    file: String,
    before: Content,
    /// The state the turn left it in, once the turn has ended.
    left: Option<String>,
    /// What an undo took away, for a redo.
    after: Option<Content>,
    /// Whether somebody else changed it after the turn had.
    mixed: bool,
    /// Whether an undo was to put it back and could not.
    stuck: bool,
    /// Why no checkpoint holds it or, where nothing was kept of it either, why not.
    why: String,
}

fn text_of(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

impl Content {
    fn to_json(&self) -> Value {
        json!({
            "state": self.state,
            "size": self.size,
            "mode": self.mode,
            "copy": self.copy,
        })
    }

    fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            state: text_of(&value["state"])?,
            size: value["size"].as_u64().unwrap_or_default(),
            mode: value["mode"].as_u64().and_then(|mode| mode.try_into().ok()),
            copy: text_of(&value["copy"]),
            ..Self::default()
        })
    }
}

impl Content {
    /// Whether what it held is kept.
    const fn is_held(&self) -> bool {
        self.bytes.is_some() || self.copy.is_some()
    }

    /// Why nothing is kept of it, when at most `most` bytes could have been.
    fn reason(&self, most: u64) -> String {
        if let Some(to) = self.link() {
            return format!("it was a link to {to}");
        }
        match self.state.as_str() {
            "" | NOT_A_FILE => "",
            _ if self.is_held() => "",
            _ if self.size > MOST_OF_A_TURN => "it is over 64 MiB",
            _ if self.size > most => "too much was changed in one turn to keep all of it",
            _ => "it could not be read",
        }
        .to_owned()
    }
}

impl Kept {
    /// Whether the turn left something else than it found. A folder it made is nothing to
    /// take back, and neither is one that was made again.
    fn is_changed(&self) -> bool {
        let left = self.left.as_deref().unwrap_or_default();
        let made = self.before.is_absent() && left == NOT_A_FILE;
        let again = self.why == crate::gone::CAN_BE_MADE && !left.is_empty();
        left != self.before.state && !made && !again
    }

    fn missed(&self) -> Missed {
        Missed {
            path: display_path(&self.file),
            why: self.why.clone(),
        }
    }
}

/// By hand, which takes less room in the program than a derived reader.
impl Kept {
    fn to_json(&self) -> Value {
        json!({
            "file": self.file,
            "before": self.before.to_json(),
            "left": self.left,
            "after": self.after.as_ref().map(Content::to_json),
            "mixed": self.mixed,
            "stuck": self.stuck,
            "why": self.why,
        })
    }

    fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            file: text_of(&value["file"])?,
            before: Content::from_json(&value["before"])?,
            left: text_of(&value["left"]),
            after: Content::from_json(&value["after"]),
            mixed: value["mixed"] == true,
            stuck: value["stuck"] == true,
            why: text_of(&value["why"]).unwrap_or_default(),
        })
    }
}

/// A file a restore had to leave as it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Missed {
    pub path: String,
    pub why: String,
}

impl Missed {
    /// The line for it below the files that went back, or that would.
    pub fn line(&self, done: bool) -> String {
        let what = if done {
            "not restored"
        } else {
            "stays as it is"
        };
        format!("{what}: {} ({})", self.path, self.why)
    }
}

/// One file to put back, from the state it should be in.
struct Move {
    file: String,
    target: Content,
    /// The turn whose folder has the copy of the target.
    from: u64,
    /// `None` when that is not known.
    expected: Option<String>,
    mixed: bool,
    why: String,
    /// The turn that keeps what is replaced.
    newest: u64,
    /// Whether it is only left over from an earlier try.
    rest: bool,
}

/// A turn whose files are to go back or forward.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Of {
    pub turn: u64,
    /// Whether that was done before, but for files that could not be written.
    pub rest: bool,
}

impl Of {
    pub const fn all(turn: u64) -> Self {
        Self { turn, rest: false }
    }

    const fn rest(turn: u64) -> Self {
        Self { turn, rest: true }
    }
}

/// Which way the files go.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Way {
    Back,
    Forward,
}

/// What came of the files no checkpoint holds.
#[derive(Default)]
pub struct Moved {
    /// From what each file held to what it holds.
    pub changes: Vec<FileChange>,
    pub missed: Vec<Missed>,
}

/// The files of a session that no checkpoint holds, by the turn that changed them.
#[derive(Debug, Default)]
pub struct Beside {
    folder: Utf8PathBuf,
    workspace: Utf8PathBuf,
    turns: SortedMap<u64, Vec<Kept>>,
    /// The turn that runs, or ran last.
    turn: u64,
    /// Whether it still does. What changes until the next one is not the session's.
    runs: bool,
    /// The files its first snapshot left out, each with its size and time, and whether
    /// there was one that told.
    large: Vec<(String, String)>,
    looked: bool,
}

impl Beside {
    /// What `folder` has from an earlier run in `workspace`.
    pub fn open(folder: Utf8PathBuf, workspace: &Utf8Path) -> Self {
        let mut turns = SortedMap::new();
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            let turn = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok());
            let index = std::fs::read(entry.path().join("index.json")).ok();
            let index = index.and_then(|index| serde_json::from_slice::<Value>(&index).ok());
            if let (Some(turn), Some(Value::Array(kept))) = (turn, index) {
                turns.insert(turn, kept.iter().filter_map(Kept::from_json).collect());
            }
        }
        Self {
            folder,
            workspace: spelled(workspace),
            turns,
            ..Self::default()
        }
    }

    /// Leaves out the turns that were in another folder: the names of their files are not
    /// those of files here.
    pub fn leave_out(&mut self, elsewhere: impl Fn(u64) -> bool) {
        self.turns.retain(|turn, _| !elsewhere(*turn));
    }

    /// The turns that changed such files, or may have.
    pub fn turns(&self) -> impl Iterator<Item = u64> {
        self.turns.keys().copied()
    }

    /// Notes which turn the changes to come belong to.
    pub fn begin(&mut self, turn: u64) {
        if self.turn != turn {
            self.turn = turn;
            self.runs = true;
            self.large.clear();
            self.looked = false;
        }
    }

    /// Notes the files a snapshot at the start of the turn left out for their size, to
    /// tell later whether a command changed one.
    pub fn note_large(&mut self, files: &[String]) {
        self.looked = true;
        self.large = files
            .iter()
            .filter_map(|file| {
                let meta = std::fs::metadata(place(&self.workspace, file)).ok()?;
                meta.is_file().then(|| (file.clone(), size_and_time(&meta)))
            })
            .collect();
    }

    /// The files the first snapshot of the turn left out.
    pub fn left_out(&self) -> impl Iterator<Item = &String> {
        self.large.iter().map(|(file, _)| file)
    }

    /// Keeps what `files` hold, before a call changes them, and notes the folders of which
    /// nothing can be kept. A few files are on disk before that. Of the thousands a command
    /// can name, those that are needed are when the turn ends.
    pub fn remember(&mut self, files: &[String], missed: &[Missed]) {
        if !self.runs {
            return;
        }
        let turn = self.turn;
        let folder = self.folder_of(turn);
        let kept = self.turns.entry(turn).or_default();
        let before = kept.len();
        let mut known: HashSet<String> = kept.iter().map(|kept| kept.file.clone()).collect();
        let held = kept.iter().filter(|kept| kept.before.is_held());
        let mut bytes: u64 = held.map(|kept| kept.before.size).sum();
        for file in files {
            if !known.insert(file.clone()) {
                continue;
            }
            let path = place(&self.workspace, file);
            // Of one too many it is only known whether it changed.
            let most = if kept.len() < MOST_FILES {
                MOST_OF_A_TURN.saturating_sub(bytes)
            } else {
                0
            };
            let before = Content::of(&path, most);
            if before.is_held() {
                bytes = bytes.saturating_add(before.size);
            }
            kept.push(Kept {
                file: file.clone(),
                why: before.reason(most),
                before,
                ..Kept::default()
            });
        }
        for missed in missed {
            if known.insert(missed.path.clone()) {
                kept.push(Kept {
                    file: missed.path.clone(),
                    before: Content {
                        state: Content::state_of(&self.workspace, &missed.path, ""),
                        ..Content::default()
                    },
                    why: missed.why.clone(),
                    ..Kept::default()
                });
            }
        }
        if files.len() <= FEW {
            write_down(&folder, &self.workspace, &mut kept[before..], |kept| {
                Some(&mut kept.before)
            });
        }
        if kept.len() > before {
            self.save(turn);
        } else if before == 0 {
            self.turns.remove(&turn);
        }
    }

    /// Notes what the turn left its files as, once it has ended. `more` are files that were
    /// found changed and of which nothing was kept. Returns those of which nothing is kept
    /// here that could bring them back.
    pub fn leave(&mut self, turn: u64, more: Vec<Missed>) -> Vec<Missed> {
        self.runs = false;
        self.add(turn, more);
        for kept in self.turns.get_mut(&turn).into_iter().flatten() {
            let left = Content::state_of(&self.workspace, &kept.file, &kept.before.state);
            kept.left = Some(left);
        }
        self.note_names(turn);
        self.save(turn);
        let kept = self.turns.get(&turn).into_iter().flatten();
        kept.filter(|kept| kept.is_changed() && self.is_lost(turn, &kept.before))
            .map(Kept::missed)
            .collect()
    }

    /// Adds the files whose names differ from before in the case of their letters alone.
    /// Where those are one name, no checkpoint and no comparison tells.
    fn note_names(&mut self, turn: u64) {
        let Some(kept) = self
            .turns
            .get_mut(&turn)
            .filter(|_| cfg!(any(windows, target_os = "macos")))
        else {
            return;
        };
        let mut renamed = Vec::new();
        for kept in kept.iter() {
            let gone = kept.left.as_ref().is_none_or(String::is_empty);
            if gone || kept.before.is_absent() || kept.file.ends_with('/') {
                continue;
            }
            let path = place(&self.workspace, &kept.file);
            let now = spelled(&path);
            if let (Some(was), Some(is)) = (path.file_name(), now.file_name())
                && was != is
                && was.to_lowercase() == is.to_lowercase()
            {
                let named = |name: &str| format!("{NAMED}{name}");
                renamed.push(Kept {
                    file: kept.file.strip_suffix(was).unwrap_or_default().to_owned() + is,
                    before: Content {
                        state: named(was),
                        ..Content::default()
                    },
                    left: Some(named(is)),
                    ..Kept::default()
                });
            }
        }
        kept.extend(renamed);
    }

    /// Adds files of which it is only known that the turn changed them, and why nothing
    /// was kept.
    fn add(&mut self, turn: u64, files: Vec<Missed>) {
        if files.is_empty() {
            return;
        }
        let kept = self.turns.entry(turn).or_default();
        for Missed { path, why } in files {
            if !kept.iter().any(|kept| kept.file == path) {
                kept.push(Kept {
                    left: Some(Content::state_of(&self.workspace, &path, UNKNOWN)),
                    file: path,
                    before: Content {
                        state: UNKNOWN.to_owned(),
                        ..Content::default()
                    },
                    why,
                    ..Kept::default()
                });
            }
        }
    }

    /// Adds the files a command changed that were left out for their size, and those of
    /// `left_out` at the end of the turn that were not at its start, unless they are
    /// `theirs`. Nothing is kept of them, so undo can only name them.
    pub fn add_large(&mut self, turn: u64, left_out: &[String], theirs: impl Fn(&str) -> bool) {
        if turn != self.turn {
            return;
        }
        let large = std::mem::take(&mut self.large);
        if std::mem::take(&mut self.looked) {
            let known: HashSet<&str> = large.iter().map(|(file, _)| file.as_str()).collect();
            let new = left_out
                .iter()
                .filter(|file| !known.contains(file.as_str()));
            let new = new.filter(|file| {
                let meta = std::fs::metadata(place(&self.workspace, file));
                meta.is_ok_and(|meta| meta.len() > rune_session::shadow::LARGE_FILE_BYTES)
                    && !theirs(file)
            });
            let new = new.map(|file| Missed {
                path: file.clone(),
                why: NEW_AND_LARGE.to_owned(),
            });
            self.add(turn, new.collect());
        }
        for (file, was) in large {
            let is = std::fs::metadata(place(&self.workspace, &file));
            let is = is.map_or_else(|_| String::new(), |meta| size_and_time(&meta));
            let kept = self.turns.entry(turn).or_default();
            if is != was && !kept.iter().any(|kept| kept.file == file) && !theirs(&file) {
                kept.push(Kept {
                    file,
                    before: Content {
                        // Only large ones are here.
                        size: u64::MAX,
                        state: was,
                        ..Content::default()
                    },
                    left: Some(is),
                    ..Kept::default()
                });
            }
        }
        if self.turns.get(&turn).is_some_and(Vec::is_empty) {
            self.turns.remove(&turn);
        }
    }

    /// Whether the turn has files to settle.
    pub fn has(&self, turn: u64) -> bool {
        self.turns.contains_key(&turn)
    }

    /// Lets go of what the turn did not change and of what the checkpoints hold, and
    /// returns the names of the rest. `held` is asked for a file with whether it was there
    /// before the turn and after it, `why` says why the checkpoints do not hold it, and
    /// `mixed` has those somebody else changed as well.
    pub fn settle(
        &mut self,
        turn: u64,
        held: impl Fn(&str, bool, bool) -> bool,
        why: impl Fn(&str, bool) -> String,
        mixed: impl Fn(&str) -> bool,
    ) -> Vec<String> {
        let folder = self.folder_of(turn);
        let Some(kept) = self.turns.get_mut(&turn) else {
            return Vec::new();
        };
        kept.retain(|kept| {
            let left = kept.left.as_deref().unwrap_or_default();
            kept.is_changed() && !held(&kept.file, !kept.before.is_absent(), !left.is_empty())
        });
        for kept in kept.iter_mut() {
            let path = place(&self.workspace, &kept.file);
            let large = kept.before.size > rune_session::shadow::LARGE_FILE_BYTES
                || std::fs::metadata(&path)
                    .is_ok_and(|meta| meta.len() > rune_session::shadow::LARGE_FILE_BYTES);
            if kept.why.is_empty() {
                kept.why = why(&kept.file, large);
            }
            kept.mixed = mixed(&kept.file);
        }
        write_down(&folder, &self.workspace, kept, |kept| {
            Some(&mut kept.before)
        });
        sweep(&folder, kept);
        let names: Vec<String> = kept.iter().map(|kept| kept.file.clone()).collect();
        if names.is_empty() {
            self.turns.remove(&turn);
            let _ = std::fs::remove_dir_all(&folder);
        } else {
            self.save(turn);
            self.let_go_of_the_oldest();
        }
        names
    }

    /// Each file with what it held before the first of the turns `among` these changed it:
    /// nothing for one that was not there, and what is told in its place for a link and
    /// for what was not kept. One no undo could put back is there whatever became of its
    /// turn.
    pub fn before(&self, among: impl Fn(u64) -> bool) -> Vec<(String, Told)> {
        let mut files: SortedMap<&str, (u64, &Kept)> = SortedMap::new();
        for (turn, kept) in &self.turns {
            let stays = |kept: &&Kept| {
                let state = &kept.before.state;
                self.is_lost(*turn, &kept.before)
                    && Content::state_of(&self.workspace, &kept.file, state) != *state
            };
            let among = among(*turn);
            for kept in kept.iter().filter(|kept| among || stays(kept)) {
                files.entry(&kept.file).or_insert_with(|| (*turn, kept));
            }
        }
        let before = |(turn, kept): (u64, &Kept)| {
            let link = kept.before.link();
            link.map_or_else(
                || {
                    self.read(turn, &kept.before)
                        .map_err(|Lost| Was::NotKept(kept.why.clone()))
                },
                |to| Err(Was::Link(Ok(to.as_bytes().to_vec()))),
            )
        };
        let files = files.into_iter();
        files
            .map(|(file, kept)| (file.to_owned(), before(kept)))
            .collect()
    }

    /// The newest turn that changed files and is not among those `known`: nothing was
    /// recorded of it.
    pub fn unknown(&self, known: impl Fn(u64) -> bool) -> Option<u64> {
        let changed = |kept: &Kept| kept.left.as_ref() != Some(&kept.before.state);
        self.turns
            .iter()
            .rev()
            .find(|(turn, kept)| !known(**turn) && kept.iter().any(changed))
            .map(|(turn, _)| *turn)
    }

    /// The files somebody else changed since these turns, of those that would go back.
    pub fn changed_since(&self, turns: &[Of], way: Way) -> Vec<FileChange> {
        let mut found = Vec::new();
        for step in self.moves(turns, way) {
            let path = place(&self.workspace, &step.file);
            let now = Content::of(&path, u64::MAX);
            let as_left =
                step.rest || !step.mixed && self.is_as(&step.file, step.expected.as_deref());
            if now.state != step.target.state && !as_left && !self.is_lost(step.from, &step.target)
            {
                found.push(FileChange {
                    path: display_path(&step.file),
                    kind: if now.is_absent() {
                        ChangeKind::Deleted
                    } else {
                        ChangeKind::Modified
                    },
                    added: None,
                    removed: None,
                });
            }
        }
        found
    }

    /// Puts the files of these turns back, or forward again, or says with `dry_run` what
    /// that would do. What cannot be is told with the reason.
    pub fn restore(&mut self, turns: &[Of], way: Way, dry_run: bool) -> Moved {
        let mut moved = Moved::default();
        let mut ready = Vec::new();
        let mut bytes = 0_u64;
        // What goes makes room first: a file may have become a folder.
        let (gone, back): (Vec<Move>, Vec<Move>) = self
            .moves(turns, way)
            .into_iter()
            .partition(|step| step.target.is_absent());
        let mut going = gone.len();
        for step in gone.into_iter().chain(back) {
            if going == 0 {
                bytes = 0;
                self.put(std::mem::take(&mut ready), way, &mut moved);
            }
            going = going.wrapping_sub(1);
            let path = place(&self.workspace, &step.file);
            let state = &step.target.state;
            if Content::state_of(&self.workspace, &step.file, state) == *state {
                continue;
            }
            let name = state.starts_with(NAMED);
            let now = if name {
                Content {
                    state: Content::state_of(&self.workspace, &step.file, state),
                    ..Content::default()
                }
            } else {
                Content::of(&path, u64::MAX)
            };
            let as_left = step.expected.as_ref() == Some(&now.state);
            let refused = if self.is_lost(step.from, &step.target) {
                step.why.as_str()
            } else if name || now.link().is_some() && as_left {
                ""
            } else if !is_there(&path) || now.link().is_some() || now.state == NOT_A_FILE {
                // A folder on the way that is a link by now leads somewhere else.
                "something else is in its place"
            } else if let Some(why) = &now.unread {
                why
            } else if now.bytes.is_none() && !now.is_absent() {
                // Nothing is replaced that could not be had back.
                "it is too large now to be kept for /redo"
            } else {
                ""
            };
            if !refused.is_empty() {
                moved.missed.push(Missed {
                    path: display_path(&step.file),
                    why: refused.to_owned(),
                });
                continue;
            }
            let target = self.read(step.from, &step.target).unwrap_or_default();
            let change = change(&step.file, &now, &step.target, target.as_deref());
            if dry_run {
                moved.changes.push(change);
                continue;
            }
            bytes = bytes.saturating_add(now.size);
            ready.push((step, now, change));
            if bytes > MOST_OF_A_TURN {
                bytes = 0;
                self.put(std::mem::take(&mut ready), way, &mut moved);
            }
        }
        self.put(ready, way, &mut moved);
        if !dry_run && way == Way::Back {
            // Also what was found to be back already.
            let missed: HashSet<&str> = moved.missed.iter().map(|missed| &*missed.path).collect();
            for turn in turns {
                let mut changed = false;
                for kept in self.turns.get_mut(&turn.turn).into_iter().flatten() {
                    let stuck = missed.contains(display_path(&kept.file).as_str());
                    changed |= stuck != kept.stuck;
                    kept.stuck = stuck;
                }
                if changed {
                    self.save(turn.turn);
                }
            }
        }
        moved
    }

    /// Writes the files of these steps. What they hold is kept for a redo before the first
    /// of them is touched.
    fn put(&mut self, mut ready: Vec<(Move, Content, FileChange)>, way: Way, moved: &mut Moved) {
        let turns: SortedSet<u64> = ready.iter().map(|(step, ..)| step.newest).collect();
        if way == Way::Back {
            for (step, now, _) in &mut ready {
                if let Some(kept) = self.kept_mut(step) {
                    kept.after = Some(std::mem::take(now));
                }
            }
            for turn in &turns {
                let folder = self.folder_of(*turn);
                if let Some(kept) = self.turns.get_mut(turn) {
                    write_down(&folder, &self.workspace, kept, |kept| kept.after.as_mut());
                }
                self.save(*turn);
            }
        }
        let at_once = ready.len() <= FEW;
        for (step, _, change) in ready {
            let path = place(&self.workspace, &step.file);
            let bare = step.target.link().is_some() || step.target.state.starts_with(NAMED);
            let target = if bare {
                Ok(None)
            } else {
                self.read(step.from, &step.target)
            };
            let failed = match target {
                Ok(target) => {
                    let written = write(&path, &step.target, target.as_deref(), at_once);
                    if written.is_ok() && step.target.is_absent() {
                        self.remove_empty(&path);
                    }
                    written.err().map(|error| plain_reason(&error))
                }
                Err(Lost) => Some("what was kept of it cannot be read any more".to_owned()),
            };
            let done = failed.is_none();
            match failed {
                None => moved.changes.push(change),
                Some(why) => moved.missed.push(Missed {
                    path: display_path(&step.file),
                    why,
                }),
            }
            if done == (way == Way::Forward)
                && let Some(kept) = self.kept_mut(&step)
                && let Some(after) = kept.after.take()
                && done
            {
                // The turn is as if it had just run.
                kept.left = Some(after.state);
            }
        }
        for turn in turns {
            if let Some(kept) = self.turns.get(&turn) {
                sweep(&self.folder_of(turn), kept);
            }
            self.save(turn);
        }
    }

    /// Removes the folders of the project that a removed file leaves empty.
    fn remove_empty(&self, path: &Utf8Path) {
        let folders = path.ancestors().skip(1);
        for folder in folders
            .take_while(|folder| *folder != self.workspace && folder.starts_with(&self.workspace))
        {
            if std::fs::remove_dir(folder).is_err() {
                break;
            }
        }
    }

    fn kept(&self, step: &Move) -> Option<&Kept> {
        let mut kept = self.turns.get(&step.newest)?.iter();
        kept.find(|kept| kept.file == step.file)
    }

    /// The record a step ends with.
    fn kept_mut(&mut self, step: &Move) -> Option<&mut Kept> {
        let mut kept = self.turns.get_mut(&step.newest)?.iter_mut();
        kept.find(|kept| kept.file == step.file)
    }

    /// The files of `turn` that differ from what they held before it, none of which goes
    /// back with a checkpoint from the middle of it.
    pub fn of_the_middle(&self, turn: u64) -> Vec<Missed> {
        let kept = self.turns.get(&turn).into_iter().flatten();
        kept.filter(|kept| {
            let state = &kept.before.state;
            Content::state_of(&self.workspace, &kept.file, state) != *state
        })
        .map(Kept::missed)
        .collect()
    }

    /// What has to be done for these turns, oldest first: a file goes back to before the
    /// first of them that changed it, or forward to after the last.
    ///
    /// Of a turn that is only to be finished, the files count that an earlier try left as
    /// they were, and that nobody has changed since.
    fn moves(&self, turns: &[Of], way: Way) -> Vec<Move> {
        let mut moves: SortedMap<&str, Move> = SortedMap::new();
        for Of { turn, rest } in turns {
            let kept = self.turns.get(turn).into_iter().flatten();
            for kept in kept.filter(|kept| !rest || way == Way::Forward || kept.stuck) {
                let found = moves.entry(&kept.file).or_insert_with(|| Move {
                    file: kept.file.clone(),
                    target: kept.before.clone(),
                    from: *turn,
                    expected: Some(kept.before.state.clone()),
                    mixed: false,
                    why: if kept.why.is_empty() {
                        "no checkpoint holds it".to_owned()
                    } else {
                        kept.why.clone()
                    },
                    newest: *turn,
                    rest: true,
                });
                found.newest = *turn;
                found.rest &= rest;
                match way {
                    Way::Back => {
                        found.expected.clone_from(&kept.left);
                        found.mixed |= kept.mixed;
                    }
                    Way::Forward => {
                        // One undo did not take back is as the turn left it.
                        found.target = kept.after.clone().unwrap_or_else(|| Content {
                            state: found.expected.clone().unwrap_or_default(),
                            ..Content::default()
                        });
                        found.from = *turn;
                    }
                }
            }
        }
        moves.retain(|_, step| {
            let last = self.kept(step);
            let after = last.and_then(|kept| kept.after.as_ref());
            (way == Way::Back || after.is_some())
                && (!step.rest
                    || self.is_as(&step.file, step.expected.as_deref())
                    || way == Way::Back
                        && self.is_as(&step.file, after.map(|after| after.state.as_str())))
        });
        moves.into_values().collect()
    }

    /// Whether a file is in this state, as far as anybody can tell: one that cannot be read
    /// just now is said to be so, and not to have changed.
    fn is_as(&self, file: &str, state: Option<&str>) -> bool {
        let unread = || {
            let now = Content::of(&place(&self.workspace, file), u64::MAX);
            now.unread.is_some()
        };
        state.is_some_and(|state| {
            Content::state_of(&self.workspace, file, state) == state || unread()
        })
    }

    /// Of the turns that `undone` says are taken back, those with a file that is not.
    pub fn stuck(&self, undone: impl Fn(u64) -> bool) -> Vec<Of> {
        let turns = self.turns.iter().filter(|(turn, _)| undone(**turn));
        let turns = turns.filter(|(_, kept)| kept.iter().any(|kept| kept.stuck));
        turns.map(|(turn, _)| Of::rest(*turn)).collect()
    }

    /// Of the turns that are not `undone`, those with a file that was not brought forward.
    pub fn waiting(&self, undone: impl Fn(u64) -> bool) -> Vec<Of> {
        let turns = self.turns.iter().filter(|(turn, _)| !undone(**turn));
        let turns = turns.filter(|(_, kept)| kept.iter().any(|kept| kept.after.is_some()));
        turns.map(|(turn, _)| Of::rest(*turn)).collect()
    }

    /// Takes all files of these turns as not taken back so far: a run was killed while it
    /// was at that.
    pub fn stick(&mut self, turns: &[u64]) {
        for turn in turns {
            for kept in self.turns.get_mut(turn).into_iter().flatten() {
                kept.stuck = true;
            }
            self.save(*turn);
        }
    }

    /// Whether one of these files could be moved now.
    pub fn can_go_on(&self, turns: &[Of], way: Way) -> bool {
        let moves = self.moves(turns, way);
        moves
            .iter()
            .any(|step| !self.is_lost(step.from, &step.target))
    }

    /// The files of these turns that are still not back, with the reason.
    pub fn still_missed(&self, turns: &[Of]) -> Vec<Missed> {
        let moves = self.moves(turns, Way::Back).into_iter();
        let missed = moves.map(|step| Missed {
            path: display_path(&step.file),
            why: if self.is_lost(step.from, &step.target) {
                step.why
            } else {
                "it could not be written when it was to go back".to_owned()
            },
        });
        missed.collect()
    }

    /// What was kept of a file: nothing for one that was not there.
    fn read(&self, turn: u64, content: &Content) -> Before {
        if content.is_absent() {
            return Ok(None);
        }
        if let Some(bytes) = &content.bytes {
            return Ok(Some(bytes.clone()));
        }
        let copy = content.copy.as_deref().ok_or(Lost)?;
        let (name, at) = copy.split_once(':').unwrap_or((copy, "0"));
        let mut bytes = Vec::new();
        std::fs::File::open(self.folder_of(turn).join(name))
            .and_then(|mut file| {
                file.seek(SeekFrom::Start(at.parse().unwrap_or_default()))?;
                file.take(content.size).read_to_end(&mut bytes)
            })
            .map_err(|_| Lost)?;
        if hash(&bytes) == content.state {
            Ok(Some(bytes))
        } else {
            Err(Lost)
        }
    }

    /// The links these turns removed that are not there and cannot be made again.
    pub fn links(&self, turns: &[Of]) -> Vec<String> {
        let kept = |turn: &Of| self.turns.get(&turn.turn).into_iter().flatten();
        let lost = |kept: &&Kept| {
            let gone = || std::fs::symlink_metadata(place(&self.workspace, &kept.file)).is_err();
            cfg!(windows) && kept.before.link().is_some() && gone()
        };
        let kept = turns.iter().flat_map(kept).filter(lost);
        kept.map(|kept| kept.file.clone()).collect()
    }

    /// Whether nothing is left that could put a file back as it was.
    fn is_lost(&self, turn: u64, content: &Content) -> bool {
        if content.link().is_some() {
            // Windows lets only some users make one.
            return cfg!(windows);
        }
        if content.state.starts_with(NAMED) {
            return false;
        }
        let copy = content
            .copy
            .as_deref()
            .and_then(|copy| copy.split(':').next());
        let there = |copy| self.folder_of(turn).join(copy).is_file();
        !content.is_absent() && content.bytes.is_none() && !copy.is_some_and(there)
    }

    /// Removes the copies of the oldest turns when all together are too many. Undo then
    /// names these files.
    fn let_go_of_the_oldest(&mut self) {
        let mut total = 0_u64;
        let mut fewer = Vec::new();
        for (turn, kept) in self.turns.iter_mut().rev() {
            for kept in kept.iter_mut() {
                let contents = [Some(&mut kept.before), kept.after.as_mut()];
                for content in contents.into_iter().flatten() {
                    if content.copy.is_some() {
                        total = total.saturating_add(content.size);
                        if total > MOST {
                            content.copy = None;
                            "only the newest 256 MiB of a session are kept"
                                .clone_into(&mut kept.why);
                            fewer.push(*turn);
                        }
                    }
                }
            }
        }
        fewer.dedup();
        for turn in fewer {
            if let Some(kept) = self.turns.get(&turn) {
                sweep(&self.folder_of(turn), kept);
            }
            self.save(turn);
        }
    }

    fn folder_of(&self, turn: u64) -> Utf8PathBuf {
        self.folder.join(turn.to_string())
    }

    /// Writes down what is kept of a turn. A failure leaves it in memory, where this run
    /// still finds it.
    fn save(&self, turn: u64) {
        if let Some(kept) = self.turns.get(&turn) {
            let index: Value = kept.iter().map(Kept::to_json).collect();
            let folder = self.folder_of(turn);
            // Whole or not at all: it is all that says which copy is of which file.
            let _ = private_folder(&folder).and_then(|()| {
                let index = index.to_string();
                rune_core::paths::write_private_atomic(&folder.join("index.json"), &index)
            });
        }
    }
}

/// Nothing is left of what a file held.
#[derive(Debug)]
struct Lost;

/// What a file held, or what is said in its place.
type Told = std::result::Result<Option<Vec<u8>>, Was>;

/// What a file held, nothing for one that was not there.
type Before = std::result::Result<Option<Vec<u8>>, Lost>;

/// Writes a file into the folder of a turn. That folder and the one around it are made so
/// that nobody else can look into them.
fn write_into(folder: &Utf8Path, name: &str, bytes: &[u8]) -> Result<()> {
    private_folder(folder)?;
    rune_core::paths::write_private_bytes(&folder.join(name), bytes)
}

fn private_folder(folder: &Utf8Path) -> Result<()> {
    if let Some(around) = folder.parent() {
        rune_core::paths::create_dir_private(around)?;
    }
    rune_core::paths::create_dir_private(folder)
}

/// Moves what files held, what `which` picks of each, out of memory into `folder`, unless
/// it may be a secret: of those nothing is written down. A failure leaves it in memory.
fn write_down(
    folder: &Utf8Path,
    workspace: &Utf8Path,
    kept: &mut [Kept],
    which: fn(&mut Kept) -> Option<&mut Content>,
) {
    let private = rune_core::private_files::PrivateFiles::current();
    let root = |path: &Utf8Path| path.ancestors().last().map(Utf8Path::to_owned);
    let everywhere = root(workspace).unwrap_or_default();
    let below = private.below(workspace, &everywhere);
    let mut ready: Vec<&mut Content> = Vec::new();
    for kept in kept {
        if which(kept).is_none_or(|content| content.bytes.is_none()) {
            continue;
        }
        let path = place(workspace, &kept.file);
        let elsewhere = root(&path).filter(|root| *root != everywhere);
        let secret = || {
            rune_core::secrets::names_env_file(&kept.file)
                || elsewhere.map_or_else(
                    || below.holds(&path),
                    |root| private.below(workspace, &root).holds(&path),
                )
        };
        if secret() {
            SECRET.clone_into(&mut kept.why);
        } else {
            ready.extend(which(kept));
        }
    }
    if ready.is_empty() {
        return;
    }
    let names = std::fs::read_dir(folder).into_iter().flatten().flatten();
    let numbers = names.filter_map(|name| name.file_name().to_str()?.parse::<usize>().ok());
    let mut number = numbers.max().map_or(0, |last| last.saturating_add(1));
    if ready.len() <= FEW {
        for content in ready {
            let bytes = content.bytes.as_deref().unwrap_or_default();
            if write_into(folder, &number.to_string(), bytes).is_ok() {
                content.copy = Some(number.to_string());
                content.bytes = None;
            }
            number = number.saturating_add(1);
        }
        return;
    }
    let mut all = Vec::new();
    let mut starts = Vec::new();
    for content in &ready {
        starts.push(all.len());
        all.extend_from_slice(content.bytes.as_deref().unwrap_or_default());
    }
    if write_into(folder, &number.to_string(), &all).is_ok() {
        for (content, start) in ready.into_iter().zip(starts) {
            content.copy = Some(format!("{number}:{start}"));
            content.bytes = None;
        }
    }
}

/// Removes the copies in the folder of a turn that no record names any more.
fn sweep(folder: &Utf8Path, kept: &[Kept]) {
    let named: HashSet<&str> = kept
        .iter()
        .flat_map(|kept| [Some(&kept.before), kept.after.as_ref()])
        .filter_map(|content| content?.copy.as_deref()?.split(':').next())
        .collect();
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let copy = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.parse::<usize>().is_ok() && !named.contains(name));
        if copy {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Where a file of these records is: part by part, since the long form of a path on
/// Windows does not know `/`. `workspace` is [`spelled`].
fn place(workspace: &Utf8Path, file: &str) -> Utf8PathBuf {
    let file = Utf8Path::new(file);
    let mut path = if file.is_absolute() {
        Utf8PathBuf::new()
    } else {
        workspace.to_owned()
    };
    for part in file.components() {
        if part != Utf8Component::CurDir {
            path.push(part);
        }
    }
    path
}

/// Whether nothing on the way to a file has become a link that leads somewhere else. The
/// case of its own name may have changed.
fn is_there(path: &Utf8Path) -> bool {
    let real = spelled(path);
    real == path
        || cfg!(any(windows, target_os = "macos"))
            && real.as_str().to_lowercase() == path.as_str().to_lowercase()
}

/// Makes a file what `target` says, with these bytes, or removes it.
fn write(
    path: &Utf8Path,
    target: &Content,
    bytes: Option<&[u8]>,
    at_once: bool,
) -> std::io::Result<()> {
    #[cfg(unix)]
    if let Some(to) = target.link() {
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder)?;
        }
        return std::os::unix::fs::symlink(to, path);
    }
    if let Some(name) = target.state.strip_prefix(NAMED) {
        return std::fs::rename(spelled(path), path.with_file_name(name));
    }
    match bytes {
        Some(bytes) => put_in_place(path, bytes, target.mode, at_once),
        None => std::fs::remove_file(path),
    }
}

/// What a file goes through, with its lines counted where both sides are text.
fn change(file: &str, now: &Content, to: &Content, target: Option<&[u8]>) -> FileChange {
    let kind = if to.is_absent() {
        ChangeKind::Deleted
    } else if now.is_absent() {
        ChangeKind::Added
    } else {
        ChangeKind::Modified
    };
    let text = |bytes: Option<&[u8]>| {
        let bytes = bytes.unwrap_or_default();
        let shown = bytes.len() <= COUNTED && !bytes.contains(&0);
        shown
            .then(|| String::from_utf8(bytes.to_vec()).ok())
            .flatten()
    };
    let known = |content: &Content, bytes: Option<&[u8]>| bytes.is_some() || content.is_absent();
    let known = known(now, now.bytes.as_deref()) && known(to, target);
    let counts = text(now.bytes.as_deref())
        .zip(text(target))
        .filter(|_| known)
        .map(|(old, new)| {
            let hunks = diff::hunks(&old, &new, 0);
            let count = |op: Op| {
                let lines = hunks.iter().flat_map(|hunk| &hunk.lines);
                lines.filter(|line| line.op == op).count() as u64
            };
            (count(Op::Added), count(Op::Removed))
        });
    FileChange {
        path: display_path(file),
        kind,
        added: counts.map(|(added, _)| added),
        removed: counts.map(|(_, removed)| removed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn places() -> (tempfile::TempDir, Utf8PathBuf, Beside) {
        let root = tempfile::tempdir().expect("temp");
        let base = Utf8PathBuf::from_path_buf(root.path().to_owned()).expect("utf8");
        let work = base.join("work");
        std::fs::create_dir(&work).expect("folder");
        let beside = Beside::open(base.join("beside"), &work);
        (root, work, beside)
    }

    fn settled(beside: &mut Beside, turn: u64) -> usize {
        beside.leave(turn, Vec::new());
        let nothing_held = |_: &str, _, _| false;
        let why = |_: &str, _| "a reason".to_owned();
        beside.settle(turn, nothing_held, why, |_| false).len()
    }

    /// Of what is too much to keep, a change is still told, and no change is none.
    #[test]
    fn files_beyond_the_most_that_is_kept_are_named_when_they_changed() {
        let (_root, work, mut beside) = places();
        let names: Vec<String> = (0..MOST_FILES + 3).map(|at| format!("f{at}")).collect();
        for name in &names {
            std::fs::write(work.join(name), "before").expect("file");
        }
        beside.begin(1);
        beside.remember(&names, &[]);
        for name in [&names[0], &names[MOST_FILES + 1]] {
            std::fs::write(work.join(name), "after, which is longer").expect("file");
        }
        assert_eq!(settled(&mut beside, 1), 2);
        let moved = beside.restore(&[Of::all(1)], Way::Back, false);
        assert_eq!(moved.changes.len(), 1);
        assert_eq!(moved.missed.len(), 1);
        assert_eq!(moved.missed[0].path, names[MOST_FILES + 1]);
        assert_eq!(
            moved.missed[0].line(true),
            format!(
                "not restored: {} (too much was changed in one turn to keep all of it)",
                moved.missed[0].path
            )
        );
        let read = std::fs::read_to_string(work.join(&names[0])).expect("file");
        assert_eq!(read, "before");
    }

    /// What the user changes between two turns, or before the first, is not the session's.
    #[test]
    fn only_a_running_turn_keeps_files() {
        let (_root, work, mut beside) = places();
        let file = ["a".to_owned()];
        std::fs::write(work.join("a"), "one").expect("file");
        beside.remember(&file, &[]);
        beside.begin(0);
        beside.remember(&file, &[]);
        beside.begin(1);
        beside.leave(1, Vec::new());
        beside.remember(&file, &[]);
        assert_eq!(beside.turns().count(), 0);
        beside.begin(2);
        beside.remember(&file, &[]);
        assert_eq!(beside.turns().collect::<Vec<_>>(), [2]);
        assert_eq!(settled(&mut beside, 2), 0, "it did not change");
        assert_eq!(beside.turns().count(), 0);
    }
}

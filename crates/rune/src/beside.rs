//! What files held that no checkpoint holds, so that undo can put them back too.
//!
//! Git ignores some files, others are in a repository of their own, larger than a
//! snapshot takes, or outside the project. What a call names is kept before the call
//! changes it: in the folder of the session, so that a later run finds it, or only in
//! memory where it may be a secret. At the end of the turn what the checkpoints hold is
//! let go again, and the rest is put back by the same undo.

use std::time::UNIX_EPOCH;

use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use rune_core::SortedMap;
use rune_core::error::Result;
use rune_core::paths::{is_absent, plain_reason, put_in_place};
use rune_session::shadow::{ChangeKind, FileChange};
use rune_term::diff::{self, Op};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::checkpoint::spelled;

/// The folder in that of a session.
pub const FOLDER: &str = "beside";
/// Most bytes kept of the files of one turn, and most read to tell whether one changed.
const MOST_OF_A_TURN: u64 = 64 * 1024 * 1024;
/// Most bytes kept of all turns. Beyond it the oldest go.
const MOST: u64 = 256 * 1024 * 1024;
/// Most files kept of one turn.
const MOST_FILES: usize = 500;
/// Largest file whose changed lines are counted.
const COUNTED: usize = 1024 * 1024;
/// What is there and is no file, such as a folder.
const NOT_A_FILE: &str = "other";
/// What nobody could look at, which is not to say that nothing was there.
const UNKNOWN: &str = "unknown";
/// Before where a link leads, which is all it holds.
const LINK: &str = "link ";

/// What a file held at one moment.
#[derive(Clone, Debug, Default)]
struct Content {
    /// Tells one state of the file from another: a hash of what it held, and its size
    /// and time where that is too much to read. Empty for a file that was not there.
    state: String,
    /// How many bytes it had.
    size: u64,
    /// The copy in the folder of the turn, where there is one.
    copy: Option<String>,
    /// What is held in memory alone.
    bytes: Option<Vec<u8>>,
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
        let state = |state| bare(state, meta.len());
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
            |_| state(size_and_time(&meta)),
            |bytes| {
                let state = state(hash(&bytes));
                Self {
                    bytes: Some(bytes),
                    ..state
                }
            },
        )
    }

    /// The same, only to be compared with `state`, which may tell the file by its size
    /// and time.
    fn to_compare(path: &Utf8Path, state: &str) -> Self {
        let by_size = state.contains(' ');
        Self::of(path, if by_size { 0 } else { u64::MAX })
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
    /// Why no checkpoint holds it.
    why: String,
}

fn text_of(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

impl Content {
    fn to_json(&self) -> Value {
        json!({ "state": self.state, "size": self.size, "copy": self.copy })
    }

    fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            state: text_of(&value["state"])?,
            size: value["size"].as_u64().unwrap_or_default(),
            copy: text_of(&value["copy"]),
            bytes: None,
        })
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
    /// The files its first snapshot left out, each with its size and time.
    large: Vec<(String, String)>,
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
        }
    }

    /// Notes the files a snapshot at the start of the turn left out for their size, to
    /// tell later whether a command changed one.
    pub fn note_large(&mut self, files: &[String]) {
        self.large = files
            .iter()
            .filter_map(|file| {
                let meta = std::fs::metadata(place(&self.workspace, file)).ok()?;
                meta.is_file().then(|| (file.clone(), size_and_time(&meta)))
            })
            .collect();
    }

    /// Keeps what `files` hold, before a call changes them. A few are on disk before that.
    /// Of the hundreds a command can name, those that are needed are when the turn ends.
    pub fn remember(&mut self, files: &[String]) {
        /// Most files written down one by one.
        const FEW: usize = 20;
        if !self.runs {
            return;
        }
        let at_once = files.len() <= FEW;
        let turn = self.turn;
        let folder = self.folder_of(turn);
        let kept = self.turns.entry(turn).or_default();
        let known = kept.len();
        let mut bytes: u64 = kept.iter().map(|kept| kept.before.size).sum();
        for file in files {
            if kept.iter().any(|kept| kept.file == *file) {
                continue;
            }
            let path = place(&self.workspace, file);
            // Of one too many it is only known whether it changed.
            let most = if kept.len() < MOST_FILES {
                MOST_OF_A_TURN.saturating_sub(bytes)
            } else {
                0
            };
            let mut before = Content::of(&path, most);
            if at_once {
                write_down(&folder, &self.workspace, file, &mut before);
            }
            if before.bytes.is_some() || before.copy.is_some() {
                bytes = bytes.saturating_add(before.size);
            }
            kept.push(Kept {
                file: file.clone(),
                before,
                ..Kept::default()
            });
        }
        if kept.len() > known {
            self.save(turn);
        } else if known == 0 {
            self.turns.remove(&turn);
        }
    }

    /// Notes what the turn left its files as, once it has ended.
    pub fn leave(&mut self, turn: u64) {
        self.runs = false;
        for kept in self.turns.get_mut(&turn).into_iter().flatten() {
            let path = place(&self.workspace, &kept.file);
            kept.left = Some(Content::to_compare(&path, &kept.before.state).state);
        }
        self.save(turn);
    }

    /// Adds the files a command changed that were left out for their size. Nothing is
    /// kept of them, so undo can only name them.
    pub fn add_large(&mut self, turn: u64) {
        if turn != self.turn {
            return;
        }
        for (file, was) in std::mem::take(&mut self.large) {
            let is = std::fs::metadata(place(&self.workspace, &file));
            let is = is.map_or_else(|_| String::new(), |meta| size_and_time(&meta));
            let kept = self.turns.entry(turn).or_default();
            if is != was && !kept.iter().any(|kept| kept.file == file) {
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
            let stays = left != kept.before.state
                && !held(&kept.file, !kept.before.is_absent(), !left.is_empty());
            if let Some(copy) = kept.before.copy.as_ref().filter(|_| !stays) {
                let _ = std::fs::remove_file(folder.join(copy));
            }
            stays
        });
        for kept in kept.iter_mut() {
            let path = place(&self.workspace, &kept.file);
            let large = kept.before.size > rune_session::shadow::LARGE_FILE_BYTES
                || std::fs::metadata(&path)
                    .is_ok_and(|meta| meta.len() > rune_session::shadow::LARGE_FILE_BYTES);
            kept.why = why(&kept.file, large);
            kept.mixed = mixed(&kept.file);
            write_down(&folder, &self.workspace, &kept.file, &mut kept.before);
        }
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
    /// nothing for one that was not there, and an error for one of which nothing was kept.
    /// One no undo could put back is there whatever became of its turn.
    pub fn before(&self, among: impl Fn(u64) -> bool) -> Vec<(String, Before)> {
        let mut files: SortedMap<&str, (u64, &Content)> = SortedMap::new();
        for (turn, kept) in &self.turns {
            let stays = |kept: &&Kept| {
                let state = &kept.before.state;
                let is = || Content::to_compare(&place(&self.workspace, &kept.file), state);
                self.read(*turn, &kept.before).is_err() && is().state != *state
            };
            let among = among(*turn);
            for kept in kept.iter().filter(|kept| among || stays(kept)) {
                files
                    .entry(&kept.file)
                    .or_insert_with(|| (*turn, &kept.before));
            }
        }
        files
            .into_iter()
            .map(|(file, (turn, content))| (file.to_owned(), self.read(turn, content)))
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
    pub fn changed_since(&self, turns: &[u64], way: Way) -> Vec<FileChange> {
        let mut found = Vec::new();
        for step in self.moves(turns, way) {
            let path = place(&self.workspace, &step.file);
            let now = Content::of(&path, u64::MAX);
            let as_left = !step.mixed
                && step.expected.as_ref().is_some_and(|expected| {
                    Content::to_compare(&path, expected).state == *expected
                });
            if now.state != step.target.state
                && !as_left
                && self.read(step.from, &step.target).is_ok()
            {
                found.push(FileChange {
                    path: step.file,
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
    pub fn restore(&mut self, turns: &[u64], way: Way, dry_run: bool) -> Moved {
        let mut moved = Moved::default();
        for step in self.moves(turns, way) {
            let path = place(&self.workspace, &step.file);
            if Content::to_compare(&path, &step.target.state).state == step.target.state {
                continue;
            }
            let now = Content::of(&path, u64::MAX);
            let missed = |why: String| Missed {
                path: step.file.clone(),
                why,
            };
            let Ok(target) = self.read(step.from, &step.target) else {
                moved.missed.push(missed(step.why));
                continue;
            };
            // A folder on the way that is a link by now leads somewhere else.
            if spelled(&path) != path || now.state == NOT_A_FILE || now.state.starts_with(LINK) {
                moved
                    .missed
                    .push(missed("something else is in its place".to_owned()));
                continue;
            }
            // Nothing is replaced that could not be had back.
            if now.bytes.is_none() && !now.is_absent() {
                let why = "it is too large now to be kept for /redo";
                moved.missed.push(missed(why.to_owned()));
                continue;
            }
            let change = change(&step.file, now.bytes.as_deref(), &now, target.as_deref());
            if !dry_run {
                if way == Way::Back {
                    self.keep_after(step.newest, &step.file, now);
                }
                if let Err(error) = write(&path, target.as_deref()) {
                    moved.missed.push(missed(plain_reason(&error)));
                    continue;
                }
                if way == Way::Forward {
                    self.forget_after(step.newest, &step.file);
                }
            }
            moved.changes.push(change);
        }
        moved
    }

    /// The files of `turn` that differ from what they held before it, none of which goes
    /// back with a checkpoint from the middle of it.
    pub fn of_the_middle(&self, turn: u64) -> Vec<Missed> {
        let kept = self.turns.get(&turn).into_iter().flatten();
        kept.filter(|kept| {
            let path = place(&self.workspace, &kept.file);
            Content::to_compare(&path, &kept.before.state).state != kept.before.state
        })
        .map(|kept| Missed {
            path: kept.file.clone(),
            why: kept.why.clone(),
        })
        .collect()
    }

    /// What has to be done for these turns, oldest first: a file goes back to before the
    /// first of them that changed it, or forward to after the last.
    fn moves(&self, turns: &[u64], way: Way) -> Vec<Move> {
        let mut moves: SortedMap<&str, Move> = SortedMap::new();
        for turn in turns {
            for kept in self.turns.get(turn).into_iter().flatten() {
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
                });
                found.newest = *turn;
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
        if way == Way::Forward {
            moves.retain(|file, step| {
                let last = self.turns.get(&step.newest).into_iter().flatten();
                last.filter(|kept| kept.file == **file)
                    .any(|kept| kept.after.is_some())
            });
        }
        moves.into_values().collect()
    }

    /// What was kept of a file: nothing for one that was not there.
    fn read(&self, turn: u64, content: &Content) -> Before {
        if content.is_absent() {
            return Ok(None);
        }
        if let Some(bytes) = &content.bytes {
            return Ok(Some(bytes.clone()));
        }
        let copy = content.copy.as_ref().ok_or(Lost)?;
        let bytes = std::fs::read(self.folder_of(turn).join(copy)).map_err(|_| Lost)?;
        if hash(&bytes) == content.state {
            Ok(Some(bytes))
        } else {
            Err(Lost)
        }
    }

    /// Keeps what an undo is about to replace.
    fn keep_after(&mut self, turn: u64, file: &str, mut now: Content) {
        let folder = self.folder_of(turn);
        let mut kept = self.turns.get_mut(&turn).into_iter().flatten();
        if let Some(kept) = kept.find(|kept| kept.file == file) {
            write_down(&folder, &self.workspace, file, &mut now);
            kept.after = Some(now);
        }
        self.save(turn);
    }

    /// The turn is as if it had just run.
    fn forget_after(&mut self, turn: u64, file: &str) {
        let folder = self.folder_of(turn);
        let kept = self.turns.get_mut(&turn).into_iter().flatten();
        for kept in kept.filter(|kept| kept.file == file) {
            if let Some(after) = kept.after.take() {
                if let Some(copy) = &after.copy {
                    let _ = std::fs::remove_file(folder.join(copy));
                }
                kept.left = Some(after.state);
            }
        }
        self.save(turn);
    }

    /// Removes the copies of the oldest turns when all together are too many. Undo then
    /// names these files.
    fn let_go_of_the_oldest(&mut self) {
        let folder = self.folder.clone();
        let mut total = 0_u64;
        for (turn, kept) in self.turns.iter_mut().rev() {
            let folder = folder.join(turn.to_string());
            for content in kept
                .iter_mut()
                .flat_map(|kept| [Some(&mut kept.before), kept.after.as_mut()])
                .flatten()
            {
                let Some(copy) = &content.copy else {
                    continue;
                };
                let copy = folder.join(copy);
                total = total.saturating_add(std::fs::metadata(&copy).map_or(0, |meta| meta.len()));
                if total > MOST {
                    let _ = std::fs::remove_file(copy);
                }
            }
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
            let _ = write_into(
                &self.folder_of(turn),
                "index.json",
                index.to_string().as_bytes(),
            );
        }
    }
}

/// Nothing is left of what a file held.
pub struct Lost;

/// What a file held, nothing for one that was not there.
pub type Before = std::result::Result<Option<Vec<u8>>, Lost>;

/// Writes a file into the folder of a turn. That folder and the one around it are made so
/// that nobody else can look into them.
fn write_into(folder: &Utf8Path, name: &str, bytes: &[u8]) -> Result<()> {
    if let Some(around) = folder.parent() {
        rune_core::paths::create_dir_private(around)?;
    }
    rune_core::paths::create_dir_private(folder)?;
    rune_core::paths::write_private_bytes(&folder.join(name), bytes)
}

/// Moves what a file held out of memory into a copy in `folder`, unless it may be a
/// secret: of those nothing is written down.
fn write_down(folder: &Utf8Path, workspace: &Utf8Path, file: &str, content: &mut Content) {
    let Some(bytes) = &content.bytes else {
        return;
    };
    let path = place(workspace, file);
    let private = || {
        let everywhere = path.ancestors().last().unwrap_or(&path);
        let private = rune_core::private_files::PrivateFiles::current();
        private.below(workspace, everywhere).holds(&path)
    };
    if rune_core::secrets::names_env_file(file) || private() {
        return;
    }
    let mut number = std::fs::read_dir(folder).map_or(0, Iterator::count);
    while folder.join(number.to_string()).exists() {
        number = number.saturating_add(1);
    }
    let name = number.to_string();
    if write_into(folder, &name, bytes).is_ok() {
        content.copy = Some(name);
        content.bytes = None;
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

/// Makes a file hold `target`, or removes it.
fn write(path: &Utf8Path, target: Option<&[u8]>) -> std::io::Result<()> {
    match target {
        Some(bytes) => put_in_place(path, bytes, None),
        None => std::fs::remove_file(path),
    }
}

/// What a file goes through, with its lines counted where both sides are text.
fn change(file: &str, now: Option<&[u8]>, is: &Content, target: Option<&[u8]>) -> FileChange {
    let kind = match target {
        None => ChangeKind::Deleted,
        Some(_) if is.is_absent() => ChangeKind::Added,
        Some(_) => ChangeKind::Modified,
    };
    let text = |bytes: Option<&[u8]>| {
        let bytes = bytes.unwrap_or_default();
        let shown = bytes.len() <= COUNTED && !bytes.contains(&0);
        shown
            .then(|| String::from_utf8(bytes.to_vec()).ok())
            .flatten()
    };
    let known = now.is_some() || is.is_absent();
    let counts = text(now)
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
        path: file.to_owned(),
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
        beside.leave(turn);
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
        beside.remember(&names);
        for name in [&names[0], &names[MOST_FILES + 1]] {
            std::fs::write(work.join(name), "after, which is longer").expect("file");
        }
        assert_eq!(settled(&mut beside, 1), 2);
        let moved = beside.restore(&[1], Way::Back, false);
        assert_eq!(moved.changes.len(), 1);
        assert_eq!(moved.missed.len(), 1);
        assert_eq!(moved.missed[0].path, names[MOST_FILES + 1]);
        assert_eq!(
            moved.missed[0].line(true),
            format!("not restored: {} (a reason)", moved.missed[0].path)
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
        beside.remember(&file);
        beside.begin(0);
        beside.remember(&file);
        beside.begin(1);
        beside.leave(1);
        beside.remember(&file);
        assert_eq!(beside.turns().count(), 0);
        beside.begin(2);
        beside.remember(&file);
        assert_eq!(beside.turns().collect::<Vec<_>>(), [2]);
        assert_eq!(settled(&mut beside, 2), 0, "it did not change");
        assert_eq!(beside.turns().count(), 0);
    }
}

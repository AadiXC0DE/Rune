//! Workspace snapshots in a private git directory.
//!
//! The shadow directory lives under the state root and has its own index, so
//! the workspace's repository, index, refs and hooks are never read or written.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::{self, Paths};
use rune_core::private_files::{Below, PrivateFiles};
use rune_core::{SortedMap, SortedSet};
use rune_exec::session::{Input, POLL_INTERVAL, Process};
use sha2::{Digest as _, Sha256};

use crate::event::SessionEvent;

mod back;
mod exact;
mod first;
#[cfg(unix)]
mod modes;
mod touched;

pub use back::{Back, Outside, Step};
pub use touched::{Entry, HeldFile, Touched};

/// Directory under the state root that holds one shadow per workspace.
const CHECKPOINTS_DIR: &str = "checkpoints";
/// File in a shadow with the list of what the last snapshot holds.
const INDEX_FILE: &str = "rune-index";
/// File in a shadow naming the workspace it belongs to.
const WORKSPACE_FILE: &str = "rune-workspace";
/// Untracked files larger than this are left out of a snapshot.
pub const LARGE_FILE_BYTES: u64 = 2_097_152;
/// Deadline of one git command.
const DEFAULT_DEADLINE: Duration = Duration::from_secs(30);
/// Deadline of a git command that reads or stores files, which takes as long as
/// there are many. Whoever waits for a snapshot has a limit of their own.
const WRITE_DEADLINE: Duration = Duration::from_secs(600);
/// File in a store that whoever changes its index or packs holds a lock on.
const LOCK_FILE: &str = "rune-lock";
/// Most output kept from one git command.
const MAX_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
/// Deadline of the garbage collection that follows a removed session.
const GC_DEADLINE: Duration = Duration::from_secs(120);

/// A private git directory that snapshots one workspace.
#[derive(Debug)]
pub struct Shadow {
    git_dir: Utf8PathBuf,
    /// The canonical workspace, which names the store and is recorded in it.
    workspace: Utf8PathBuf,
    /// The workspace as git is given it.
    work_tree: Utf8PathBuf,
    index: Utf8PathBuf,
    exclude: Utf8PathBuf,
    /// Directory holding one folder per session, to tell which sessions still exist.
    sessions: Utf8PathBuf,
}

/// One file that differs between two trees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChange {
    pub path: String,
    pub kind: ChangeKind,
    pub added: Option<u64>,
    pub removed: Option<u64>,
}

/// How a file differs between two trees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
    /// Left as it is by a restore, since no checkpoint could bring it back.
    Kept,
    /// Another repository in the project, which a restore leaves as it is. Only the
    /// commit it is at differs.
    Repository,
    /// A link that this system does not let the user make, so a restore leaves it out.
    Link,
}

impl FileChange {
    /// The same change seen from the other side: an addition becomes a deletion.
    #[must_use]
    pub fn reversed(&self) -> Self {
        Self {
            path: self.path.clone(),
            kind: match self.kind {
                ChangeKind::Added => ChangeKind::Deleted,
                ChangeKind::Modified => ChangeKind::Modified,
                ChangeKind::Deleted => ChangeKind::Added,
                kept => kept,
            },
            added: self.removed,
            removed: self.added,
        }
    }

    /// `{A|M|D} {path} +{added} -{removed}`; binary files and deletions have no counts.
    pub fn line(&self) -> String {
        let letter = match self.kind {
            ChangeKind::Added => 'A',
            ChangeKind::Modified | ChangeKind::Repository | ChangeKind::Link => 'M',
            ChangeKind::Deleted => 'D',
            ChangeKind::Kept => return self.undo_line(true),
        };
        match (self.kind, self.added, self.removed) {
            (ChangeKind::Deleted, _, _) | (_, None, _) | (_, _, None) => {
                format!("{letter} {}", self.path)
            }
            (_, Some(added), Some(removed)) => {
                format!("{letter} {} +{added} -{removed}", self.path)
            }
        }
    }
}

impl FileChange {
    /// What undoing this change does to the file, or did when `done`:
    /// `delete {path}` for one the change created, `restore {path}` with the
    /// lines that come back and go for any other. One that stays says why.
    #[must_use]
    pub fn undo_line(&self, done: bool) -> String {
        let past = if done { "d" } else { "" };
        match (self.kind, self.added, self.removed) {
            (ChangeKind::Kept, _, _) => format!(
                "{} {} as it is, since git ignores it there",
                if done { "kept" } else { "keep" },
                self.path
            ),
            (ChangeKind::Repository | ChangeKind::Link, _, _) => format!(
                "{}: {} ({})",
                if done {
                    "not restored"
                } else {
                    "stays as it is"
                },
                self.path,
                if self.kind == ChangeKind::Link {
                    "a link, which Windows does not let Rune make"
                } else {
                    "a repository of its own"
                }
            ),
            (ChangeKind::Added, _, _) => format!("delete{past} {}", self.path),
            (_, Some(added), Some(removed)) => {
                format!("restore{past} {} +{removed} -{added}", self.path)
            }
            _ => format!("restore{past} {}", self.path),
        }
    }
}

/// A file a snapshot could not put back as it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotHeld {
    /// The file, relative to the workspace.
    pub file: String,
    /// Whether the snapshot has a file of that name, with other content.
    pub listed: bool,
}

/// What one snapshot recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub tree: String,
    pub commit: String,
    pub parent: Option<String>,
    pub skipped: Vec<String>,
}

impl Shadow {
    /// What the error of a restore names that left some files as they became.
    pub const HALF: &str = "restored_whole";

    /// The store's git directory, as git is given it.
    #[must_use]
    pub fn git_dir(&self) -> &Utf8Path {
        &self.git_dir
    }

    /// The folder a session keeps its own files in.
    #[must_use]
    pub fn session_folder(&self, session: &str) -> Utf8PathBuf {
        self.sessions.join(session)
    }

    /// The workspace, by its canonical path.
    #[must_use]
    pub fn workspace(&self) -> &Utf8Path {
        &self.workspace
    }

    /// Opens or creates the shadow for a workspace. None when git is missing or the
    /// workspace is not inside a git work tree.
    pub fn open(paths: &Paths, workspace: &Utf8Path) -> Result<Option<Self>> {
        let workspace = rune_policy::trust::canonical_workspace(workspace);
        if git_root(&workspace).is_none() || !git_available(&workspace) {
            return Ok(None);
        }
        let home = paths::home_directory()
            .is_some_and(|home| rune_policy::trust::canonical_workspace(&home) == workspace);
        if home || workspace.parent().is_none() {
            return Err(RuneError::new(
                ErrorCode::Unsupported,
                format!(
                    "{} is not kept, since that would copy everything in it; start in the \
                     folder of a project",
                    if home {
                        "a home folder"
                    } else {
                        "a whole drive"
                    }
                ),
            ));
        }
        let shadow = Self::at(paths, workspace);
        let marker = shadow.git_dir.join(WORKSPACE_FILE);
        match std::fs::read_to_string(&marker) {
            Ok(recorded) => {
                let recorded = recorded.trim_end_matches(['\n', '\r']);
                if recorded != shadow.workspace.as_str() {
                    return Err(RuneError::new(
                        ErrorCode::Internal,
                        format!("checkpoint store {} belongs to {recorded}", shadow.git_dir),
                    ));
                }
                shadow.make_private()?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                paths.ensure_roots()?;
                let stores = paths.state_root.join(CHECKPOINTS_DIR);
                paths::create_dir_private(&stores)?;
                if !shadow.take_over(&stores) {
                    shadow.create()?;
                }
            }
            Err(error) => return Err(error.into()),
        }
        Ok(Some(shadow))
    }

    /// Takes over the store of this folder from before the case of its name was changed.
    fn take_over(&self, stores: &Utf8Path) -> bool {
        let stores = stores.read_dir_utf8().into_iter().flatten().flatten();
        for store in stores {
            let marker = store.path().join(WORKSPACE_FILE);
            let Ok(recorded) = std::fs::read_to_string(&marker) else {
                continue;
            };
            if rune_policy::trust::is_folder(recorded.trim_end(), &self.workspace) {
                let name = format!("{}\n", self.workspace);
                return std::fs::rename(store.path(), &self.git_dir).is_ok()
                    && paths::write_private(&self.git_dir.join(WORKSPACE_FILE), &name).is_ok();
            }
        }
        false
    }

    /// The shadow of a canonical workspace path, whether or not it exists yet.
    fn at(paths: &Paths, workspace: Utf8PathBuf) -> Self {
        let git_dir = for_git(shadow_dir(paths, &workspace));
        Self {
            index: git_dir.join(INDEX_FILE),
            exclude: git_dir.join("info").join("rune-exclude"),
            sessions: paths.sessions_dir(),
            git_dir,
            work_tree: for_git(workspace.clone()),
            workspace,
        }
    }

    /// Initialises a new shadow directory and its configuration.
    fn create(&self) -> Result<()> {
        paths::create_dir_private(&self.git_dir)?;
        // Shared as 0600, so git writes every file readable by the user alone,
        // and without the template, whose sample hooks are world-readable.
        run_git(
            &[
                "init".to_owned(),
                "--bare".to_owned(),
                "--quiet".to_owned(),
                format!("--shared={PRIVATE_SHARING}"),
                "--template=".to_owned(),
                self.git_dir.to_string(),
            ],
            &self.work_tree,
            &environment(None),
            DEFAULT_DEADLINE,
        )?;
        let hooks = self.hooks_dir();
        paths::create_dir_private(&hooks)?;
        paths::create_dir_private(&self.git_dir.join("info"))?;
        let settings = [
            ("core.sharedRepository", PRIVATE_SHARING),
            ("core.bare", "false"),
            ("core.hooksPath", hooks.as_str()),
            ("core.fsmonitor", "false"),
            ("core.autocrlf", "false"),
            ("core.quotepath", "false"),
            ("core.symlinks", "true"),
            ("gc.auto", "0"),
            ("commit.gpgsign", "false"),
            ("maintenance.auto", "false"),
        ];
        // Written at once: a command for each takes a third of a second on Windows.
        let config = self.git_dir.join("config");
        // Without what `init` wrote of the same names: a name set twice cannot be
        // changed by one command later.
        let mut text: String = std::fs::read_to_string(&config)?
            .split_inclusive('\n')
            .filter(|line| {
                let name = line.split('=').next().unwrap_or_default().trim();
                !settings.iter().any(|(key, _)| {
                    key.split_once('.')
                        .is_some_and(|(_, own)| own.eq_ignore_ascii_case(name))
                })
            })
            .collect();
        for (key, value) in settings {
            let Some((section, name)) = key.split_once('.') else {
                continue;
            };
            let value = value.replace('\\', "\\\\").replace('"', "\\\"");
            let _ = writeln!(text, "[{section}]\n\t{name} = \"{value}\"");
        }
        paths::write_private(&config, &text)?;
        self.keep_as_they_are()?;
        paths::write_private(
            &self.git_dir.join(WORKSPACE_FILE),
            &format!("{}\n", self.workspace),
        )
    }

    /// Writes a snapshot of the working tree and points `refs/rune/<session>` at it.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn snapshot(&self, session: &str, message: &str) -> Result<Snapshot> {
        let (tree, skipped) = self.stage()?;
        self.commit(session, message, tree, skipped)
    }

    /// Writes the working tree into the shadow index and returns its tree and skipped files.
    ///
    /// The first time, what git already tracks is taken over from the project's
    /// repository, which is only read.
    pub fn stage(&self) -> Result<(String, Vec<String>)> {
        let lock = self.lock();
        if lock.is_some() {
            // Whoever holds the lock is the only one, so this is from a git
            // command that was ended half way, and it would refuse every later one.
            let _ = std::fs::remove_file(format!("{}.lock", self.index));
        }
        let mut unknown = self.upgrade()?;
        if !self.index.exists() {
            self.seed();
        }
        // A private file is never copied into the store, nor kept there from
        // before it was called private.
        let private = self.private_files().relative().to_vec();
        if !private.is_empty() {
            let paths: Vec<String> = private
                .iter()
                .map(|path| format!(":(icase,literal){path}"))
                .collect();
            let mut remove = vec!["rm", "-r", "-q", "--cached", "--ignore-unmatch", "--"];
            remove.extend(paths.iter().map(String::as_str));
            self.snapshot_git(&remove, DEFAULT_DEADLINE)?;
        }
        let base = self.base_excludes();
        self.write_excludes(&base, &private)?;
        let listed = self.snapshot_git(
            &["ls-files", "-z", "--others", "--exclude-standard"],
            WRITE_DEADLINE,
        )?;
        let mut skipped = Vec::new();
        for path in listed
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
        {
            let path = String::from_utf8_lossy(path).into_owned();
            let large = std::fs::symlink_metadata(self.workspace.join(&path))
                .is_ok_and(|meta| meta.len() > LARGE_FILE_BYTES);
            if large {
                skipped.push(path);
            } else {
                unknown.push(path);
            }
        }
        skipped.sort_unstable();
        if !skipped.is_empty() {
            self.write_excludes(&base, &[private, skipped.clone()].concat())?;
        }
        self.import(&unknown)?;
        let add = ["add", "-A", "--ignore-errors", "--", "."];
        let unread = match self.snapshot_git(&add, WRITE_DEADLINE) {
            Ok(_) => Vec::new(),
            // It took in the rest. One file must not leave a turn without a
            // snapshot, and every turn after it.
            Err(failure) if failure.exit == Some(1) => self.unread()?,
            Err(failure) => return Err(failure.error),
        };
        #[cfg(unix)]
        self.record_modes();
        let tree = trimmed(&self.snapshot_git(&["write-tree"], WRITE_DEADLINE)?);
        self.note_tree(&tree, &unread)?;
        self.note_large(&tree, &skipped)?;
        skipped.extend(unread);
        Ok((tree, skipped))
    }

    /// The files `git add` could not take in: another program holds one, or a
    /// repository inside this one has no commit yet.
    fn unread(&self) -> Result<Vec<String>> {
        let mut unread = Vec::new();
        for args in [
            &["ls-files", "-z", "--others", "--exclude-standard"][..],
            &["diff-files", "-z", "--name-only", "--ignore-submodules"],
        ] {
            let listed = self.snapshot_git(args, WRITE_DEADLINE)?;
            unread.extend(
                listed
                    .split(|byte| *byte == 0)
                    .filter(|path| !path.is_empty())
                    .map(|path| String::from_utf8_lossy(path).into_owned()),
            );
        }
        Ok(unread)
    }

    /// Waits for whoever else changes this store's index or packs. None on a file
    /// system without locks, where git's own have to do.
    fn lock(&self) -> Option<std::fs::File> {
        paths::lock_private(&self.git_dir.join(LOCK_FILE)).ok()
    }

    /// The user's private files in the workspace, which no snapshot holds.
    fn private_files(&self) -> Below {
        PrivateFiles::current().below(&self.workspace, &self.workspace)
    }

    /// Whether a file, named relative to the workspace, is one of those.
    #[must_use]
    pub fn leaves_out(&self, file: &str) -> bool {
        self.private_files().holds(&self.workspace.join(file))
    }

    /// Commits a staged tree on top of the session ref and moves the ref to it.
    pub fn commit(
        &self,
        session: &str,
        message: &str,
        tree: String,
        skipped: Vec<String>,
    ) -> Result<Snapshot> {
        let reference = format!("refs/rune/{session}");
        let parent = self.parent(&reference)?;
        let mut arguments = vec!["commit-tree", tree.as_str()];
        if let Some(parent) = &parent {
            arguments.extend(["-p", parent.as_str()]);
        }
        arguments.extend(["-m", message]);
        let commit = trimmed(&self.snapshot_git(&arguments, DEFAULT_DEADLINE)?);
        self.snapshot_git(&["update-ref", &reference, &commit], DEFAULT_DEADLINE)?;
        Ok(Snapshot {
            tree,
            commit,
            parent,
            skipped,
        })
    }

    /// Files that differ from `from` to `to`; binary files have no line counts.
    pub fn diff(&self, from: &str, to: &str) -> Result<Vec<FileChange>> {
        let from = &*self.read_as_now(from, to, true)?;
        self.compare(from, to)
    }

    /// [`Self::diff`] of two trees of which neither is known to be the earlier one.
    fn compare(&self, from: &str, to: &str) -> Result<Vec<FileChange>> {
        let from = &*self.read_as_now(from, to, false)?;
        let to = &*self.read_as_now(to, from, false)?;
        let base = ["diff-tree", "-r", "-z", "--no-renames"];
        let mut status_args = base.to_vec();
        status_args.extend(["--raw", from, to]);
        let status = self.git(&status_args, DEFAULT_DEADLINE)?;
        let mut numstat_args = base.to_vec();
        numstat_args.extend(["--numstat", from, to]);
        let numstat = self.git(&numstat_args, DEFAULT_DEADLINE)?;
        let mut counts: SortedMap<String, (Option<u64>, Option<u64>)> = SortedMap::new();
        for record in numstat
            .split(|byte| *byte == 0)
            .filter(|part| !part.is_empty())
        {
            let text = String::from_utf8_lossy(record);
            let mut parts = text.splitn(3, '\t');
            if let (Some(added), Some(removed), Some(path)) =
                (parts.next(), parts.next(), parts.next())
            {
                counts.insert(path.to_owned(), (added.parse().ok(), removed.parse().ok()));
            }
        }
        let mut fields = status
            .split(|byte| *byte == 0)
            .filter(|part| !part.is_empty());
        let mut changes = Vec::new();
        // One a store from an earlier version holds is not restored either.
        let private = self.private_files();
        let links = std::cell::OnceCell::new();
        while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
            // `:<mode> <mode> <object> <object> <letter>`
            let modes = meta.get(1..14).unwrap_or_default();
            let kind = match meta.last() {
                _ if modes
                    .split(|byte| *byte == b' ')
                    .any(|mode| mode == b"160000") =>
                {
                    ChangeKind::Repository
                }
                Some(b'D') => ChangeKind::Deleted,
                _ if modes.ends_with(b"120000")
                    && !links.get_or_init(|| makes_links(&self.git_dir)) =>
                {
                    ChangeKind::Link
                }
                Some(b'A') => ChangeKind::Added,
                _ => ChangeKind::Modified,
            };
            let path = String::from_utf8_lossy(path).into_owned();
            if private.holds(&self.workspace.join(&path)) {
                continue;
            }
            let whole = !matches!(kind, ChangeKind::Repository | ChangeKind::Link);
            let counts = counts.get(&path).filter(|_| whole);
            let (added, removed) = counts.copied().unwrap_or((None, None));
            changes.push(FileChange {
                path,
                kind,
                added,
                removed,
            });
        }
        Ok(changes)
    }

    /// What making the working tree match `target` does to each file that differs
    /// from `current`, the tree it has now.
    ///
    /// A file git ignores is in a tree only while the rules said otherwise, and
    /// none has what it holds now. So one the rules of `target` ignore is not
    /// deleted, and one that is there although `current` lacks it is not written
    /// over: both are [`ChangeKind::Kept`].
    pub fn restoring(&self, current: &str, target: &str) -> Result<Vec<FileChange>> {
        let target = &*self.read_as_now(target, current, true)?;
        let mut changes = self.compare(current, target)?;
        let gone = |changes: &[FileChange]| -> Vec<String> {
            changes
                .iter()
                .filter(|change| change.kind == ChangeKind::Deleted)
                .map(|change| change.path.clone())
                .collect()
        };
        let ignored = self.ignored_by(target, &gone(&changes))?;
        let keep = |change: &mut FileChange| {
            (change.kind, change.added, change.removed) = (ChangeKind::Kept, None, None);
        };
        for change in &mut changes {
            if change.kind == ChangeKind::Deleted && ignored.contains(&change.path) {
                keep(change);
            }
        }
        // A name that only changes its case is there until the old one is deleted.
        let gone: HashSet<String> = gone(&changes)
            .iter()
            .map(|path| path.to_lowercase())
            .collect();
        for change in &mut changes {
            if change.kind == ChangeKind::Added
                && !gone.contains(&change.path.to_lowercase())
                && std::fs::symlink_metadata(self.workspace.join(&change.path))
                    .is_ok_and(|meta| !meta.is_dir())
            {
                keep(change);
            }
        }
        Ok(changes)
    }

    /// Which of `paths` the ignore rules of a tree cover. Nothing in the workspace
    /// is read or written: the rules are laid out in a folder of the store.
    fn ignored_by(&self, tree: &str, paths: &[String]) -> Result<HashSet<String>> {
        if paths.is_empty() {
            return Ok(HashSet::new());
        }
        let folder = self
            .git_dir
            .join(format!("rune-rules-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        paths::create_dir_private(&folder)?;
        let ignored = self.ignored_under(&folder, tree, paths);
        let _ = std::fs::remove_dir_all(&folder);
        ignored
    }

    fn ignored_under(
        &self,
        folder: &Utf8Path,
        tree: &str,
        paths: &[String],
    ) -> Result<HashSet<String>> {
        let listed = self.list(tree, &[])?;
        let rules = stored(&listed)
            .filter(|(path, stored)| {
                stored.mode.starts_with("100")
                    && Utf8Path::new(path).file_name() == Some(".gitignore")
                    && self.check_safe(path).is_ok()
            })
            .collect();
        self.read_files(rules, &mut |path, _, content| {
            let path = folder.join(path);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            Ok(std::fs::write(path, content)?)
        })?;
        let work_tree = format!("--work-tree={folder}");
        let answer = self.snapshot_git_with(
            &[&work_tree, "check-ignore", "--no-index", "-z", "--stdin"],
            None,
            Some(&|process| Ok(process.write(&separated(paths), DEFAULT_DEADLINE)?)),
            DEFAULT_DEADLINE,
        );
        match answer {
            Ok(ignored) => Ok(ignored
                .split(|byte| *byte == 0)
                .map(|path| String::from_utf8_lossy(path).into_owned())
                .collect()),
            // How it says that there are none.
            Err(failure) if failure.exit == Some(1) => Ok(HashSet::new()),
            Err(failure) => Err(failure.error),
        }
    }

    /// Makes the working tree match `target`, touching only paths that differ from
    /// `current`. Returns the changes applied, and what was [kept](Self::restoring).
    ///
    /// Every path is checked before anything is written, so an unsafe entry
    /// leaves the workspace as it was. So does a file that cannot be replaced, for
    /// one because another program has it open: what had changed by then goes back.
    pub fn restore(&self, current: &str, target: &str) -> Result<Vec<FileChange>> {
        let target = &*self.read_as_now(target, current, true)?;
        let changes = self.restoring(current, target)?;
        for change in &changes {
            self.check_safe(&change.path)?;
        }
        let mut done = Vec::new();
        if let Err(error) = self.put(target, &changes, &mut done) {
            return Err(self.put_back(current, &changes, &done, &error));
        }
        let kept: Vec<String> = changes
            .iter()
            .filter(|change| change.kind == ChangeKind::Kept)
            .map(|change| change.path.clone())
            .collect();
        if !kept.is_empty() {
            // The index would carry them into every later snapshot, ignored or not.
            let _lock = self.lock();
            self.snapshot_git_with(
                &["update-index", "--force-remove", "-z", "--stdin"],
                None,
                Some(&|process| Ok(process.write(&separated(&kept), DEFAULT_DEADLINE)?)),
                DEFAULT_DEADLINE,
            )
            .map_err(|failure| failure.error)?;
        }
        Ok(changes)
    }

    /// Makes the files of `changes` what `target` has, and notes in `done` those that are.
    fn put(&self, target: &str, changes: &[FileChange], done: &mut Vec<String>) -> Result<()> {
        // Deletions go first, so a directory that becomes a file (or the other
        // way round) is out of the way before the new entry is written.
        for change in changes
            .iter()
            .filter(|change| change.kind == ChangeKind::Deleted)
        {
            self.remove_path(&change.path)
                .map_err(|error| self.stuck(&change.path, &error))?;
            done.push(change.path.clone());
        }
        let written: Vec<&str> = changes
            .iter()
            .filter(|change| matches!(change.kind, ChangeKind::Added | ChangeKind::Modified))
            .map(|change| change.path.as_str())
            .collect();
        self.write_paths(target, &written, &mut |path| done.push(path.to_owned()))
    }

    /// Takes back what [`Self::put`] had `done` when it failed with `error`, and says
    /// what is left of it.
    fn put_back(
        &self,
        current: &str,
        changes: &[FileChange],
        done: &[String],
        error: &RuneError,
    ) -> RuneError {
        let mut stuck = Vec::new();
        let mut again = Vec::new();
        for change in changes.iter().filter(|change| done.contains(&change.path)) {
            if change.kind != ChangeKind::Added {
                again.push(change.path.as_str());
            } else if self.remove_path(&change.path).is_err() {
                stuck.push(change.path.as_str());
            }
        }
        for path in again {
            if self.write_paths(current, &[path], &mut |_| {}).is_err() {
                stuck.push(path);
            }
        }
        let left = if stuck.is_empty() {
            "no file was changed".to_owned()
        } else {
            format!("already changed and not put back: {}", stuck.join(", "))
        };
        let whole = stuck.is_empty();
        let error = RuneError::new(error.code(), format!("{}; {left}", error.message()))
            .with_hint("close the programs that use it, see that it can be written, and try again");
        if whole {
            error
        } else {
            error.with_invariant(Self::HALF)
        }
    }

    /// Why a file could not be put back or removed.
    fn stuck(&self, path: &str, error: &RuneError) -> RuneError {
        let folder = std::fs::symlink_metadata(self.workspace.join(path));
        let source = std::error::Error::source(error);
        let why = if folder.is_ok_and(|meta| meta.is_dir()) {
            "there is a folder in its place that has other files".to_owned()
        } else if let Some(error) = source.and_then(|error| error.downcast_ref()) {
            paths::plain_reason(error)
        } else {
            error.message().to_owned()
        };
        RuneError::new(error.code(), format!("{path} could not be put back: {why}"))
    }

    /// Notes that a session is about to put files back, as `event` will say in its log
    /// once it is done. Whoever is killed meanwhile leaves the note behind.
    pub fn begin_restore(&self, session: &str, event: &SessionEvent) -> Result<()> {
        let event = serde_json::to_string(event)
            .map_err(|error| RuneError::new(ErrorCode::Internal, error.to_string()))?;
        paths::write_private_atomic(&restore_note(&self.git_dir, session), &event)
    }

    /// Takes the note back, the files being as the log says or as they were.
    pub fn end_restore(&self, session: &str) {
        let _ = std::fs::remove_file(restore_note(&self.git_dir, session));
    }

    /// What a session was about when it was killed while it put files back.
    #[must_use]
    pub fn cut_off_restore(&self, session: &str) -> Option<SessionEvent> {
        Self::noted(&self.git_dir, session)
    }

    /// The same for the store in this folder, also while somebody works with it.
    #[must_use]
    pub fn noted(git_dir: &Utf8Path, session: &str) -> Option<SessionEvent> {
        let event = std::fs::read_to_string(restore_note(git_dir, session)).ok()?;
        serde_json::from_str(&event).ok()
    }

    /// The tree a commit or tree id names.
    pub fn tree_of(&self, object: &str) -> Result<String> {
        let spec = format!("{object}^{{tree}}");
        Ok(trimmed(&self.git(
            &["rev-parse", "--verify", &spec],
            DEFAULT_DEADLINE,
        )?))
    }

    /// Returns the first of `files`, paths relative to the workspace with `/`
    /// between their parts, that `tree` could not put back exactly as it is
    /// now, and why; `None` when it holds them all.
    ///
    /// The files are read and compared with the tree byte for byte. That a file
    /// is listed is not enough: attributes of the repository can make git store
    /// other line endings than the file has, or a pointer in place of its
    /// content.
    pub fn first_not_held(&self, tree: &str, files: &[String]) -> Result<Option<NotHeld>> {
        if files.is_empty() {
            return Ok(None);
        }
        let wanted: HashSet<&str> = files.iter().map(String::as_str).collect();
        let listed = self.git(
            &["ls-tree", "-r", "-z", "--full-tree", tree],
            DEFAULT_DEADLINE,
        )?;
        let mut held: SortedMap<&str, &str> = SortedMap::new();
        for entry in listed.split(|byte| *byte == 0) {
            // `<mode> blob <id>\t<path>`; a link or a repository inside this
            // one has another mode and is not a file this could compare.
            let Some((meta, path)) = std::str::from_utf8(entry)
                .ok()
                .and_then(|entry| entry.split_once('\t'))
            else {
                continue;
            };
            let mut fields = meta.split(' ');
            if let (Some("100644" | "100755"), Some("blob"), Some(id)) =
                (fields.next(), fields.next(), fields.next())
                && wanted.contains(path)
            {
                held.insert(path, id);
            }
        }
        let mut read = 0_u64;
        for file in files {
            let path = self.workspace.join(file);
            let whole = held.get(file.as_str()).is_some_and(|id| {
                std::fs::symlink_metadata(&path).is_ok_and(|meta| {
                    read = read.saturating_add(meta.len());
                    meta.is_file() && read <= COMPARED_BYTES
                }) && std::fs::read(&path).is_ok_and(|bytes| blob_id(&bytes) == *id)
            });
            if !whole {
                return Ok(Some(NotHeld {
                    file: file.clone(),
                    listed: held.contains_key(file.as_str()),
                }));
            }
        }
        Ok(None)
    }

    /// Refuses a path that could write outside the workspace or into a repository.
    fn check_safe(&self, path: &str) -> Result<()> {
        let refused = || {
            RuneError::new(
                ErrorCode::UnsafePath,
                format!("checkpoint path {path} is not safe to restore"),
            )
        };
        let relative = Utf8Path::new(path);
        let components: Vec<camino::Utf8Component<'_>> = relative.components().collect();
        if components.is_empty() {
            return Err(refused());
        }
        let mut directory = self.workspace.clone();
        for (index, component) in components.iter().enumerate() {
            let camino::Utf8Component::Normal(name) = component else {
                return Err(refused());
            };
            if names_git_directory(name) {
                return Err(refused());
            }
            if index.saturating_add(1) < components.len() {
                directory.push(name);
                let linked = std::fs::symlink_metadata(&directory)
                    .is_ok_and(|meta| meta.file_type().is_symlink());
                if linked {
                    return Err(refused());
                }
            }
        }
        Ok(())
    }

    /// Writes `paths` as `target` has them.
    ///
    /// Every path reaching here has passed [`Self::check_safe`]. Starting git takes
    /// longer than reading a file from it, on Windows above all, so it is asked for
    /// many files at once. `done` is told each file that is written.
    fn write_paths(&self, target: &str, paths: &[&str], done: &mut dyn FnMut(&str)) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let listed = self.list(target, paths)?;
        let held: HashMap<&str, Stored<'_>> = stored(&listed).collect();
        let mut wanted = Vec::with_capacity(paths.len());
        for path in paths {
            let stored = *held.get(path).ok_or_else(|| {
                RuneError::new(
                    ErrorCode::Internal,
                    format!("checkpoint has no entry for {path}"),
                )
            })?;
            // A repository inside the workspace has its own history.
            if stored.mode != "160000" {
                wanted.push((*path, stored));
            }
        }
        #[cfg(unix)]
        let modes = self.modes();
        self.read_files(wanted, &mut |path, stored, content| {
            #[cfg(unix)]
            self.make_folders(path, &modes)
                .map_err(|error| self.stuck(path, &error))?;
            self.write_path(
                path,
                stored.mode,
                content,
                #[cfg(unix)]
                modes.get(path).copied(),
            )
            .map_err(|error| self.stuck(path, &error))?;
            done(path);
            Ok(())
        })
    }

    /// Lists the files of a tree, for [`stored`] to read: at least `paths`, or
    /// all of them when it is empty.
    ///
    /// Git looks up the size of each file it lists, which takes seconds in a large
    /// repository, so a few are asked for by name. Names that together could be
    /// too long for a command line, or one that git would read as a pattern, have
    /// it list everything.
    fn list(&self, tree: &str, paths: &[&str]) -> Result<Vec<u8>> {
        const NAMES_BYTES: usize = 8 * 1024;
        let mut args = vec!["ls-tree", "-r", "-l", "-z", "--full-tree", tree, "--"];
        let length: usize = paths.iter().map(|path| path.len()).sum();
        if length <= NAMES_BYTES && !paths.iter().any(|path| path.starts_with(':')) {
            args.extend(paths);
        }
        self.git(&args, DEFAULT_DEADLINE)
    }

    /// Hands the content of these files to `each`, with as few gits as their size
    /// allows.
    fn read_files(&self, mut wanted: Vec<(&str, Stored<'_>)>, each: &mut Reader<'_>) -> Result<()> {
        while !wanted.is_empty() {
            let mut bytes = 0_usize;
            let fits = wanted
                .iter()
                .take_while(|(_, stored)| {
                    bytes = bytes.saturating_add(stored.size);
                    bytes <= READ_AT_ONCE
                })
                .count();
            // One that is too large on its own is still read, by itself.
            let rest = wanted.split_off(fits.clamp(1, wanted.len()));
            self.read_batch(&wanted, each)?;
            wanted = rest;
        }
        Ok(())
    }

    /// Reads these files from the store with one git.
    fn read_batch(&self, files: &[(&str, Stored<'_>)], each: &mut Reader<'_>) -> Result<()> {
        let ids: String = files
            .iter()
            .flat_map(|(_, stored)| [stored.object, "\n"])
            .collect();
        let output = self
            .snapshot_git_with(
                &["cat-file", "--batch"],
                None,
                Some(&|process| Ok(process.write(ids.as_bytes(), DEFAULT_DEADLINE)?)),
                DEFAULT_DEADLINE,
            )
            .map_err(|failure| failure.error)?;
        let mut rest = output.as_slice();
        for (path, stored) in files {
            // `<id> blob <size>\n`, the content, and a line break.
            let content = rest
                .iter()
                .position(|byte| *byte == b'\n')
                .and_then(|end| {
                    let header = std::str::from_utf8(rest.get(..end)?).ok()?;
                    let size = header
                        .strip_prefix(stored.object)?
                        .strip_prefix(" blob ")?
                        .parse::<usize>()
                        .ok()?;
                    let start = end.checked_add(1)?;
                    let stop = start.checked_add(size)?;
                    let content = rest.get(start..stop)?;
                    rest = rest.get(stop.checked_add(1)?..)?;
                    Some(content)
                })
                .ok_or_else(|| {
                    RuneError::new(
                        ErrorCode::Internal,
                        format!("the checkpoint store does not hold {path}"),
                    )
                })?;
            each(path, *stored, content)?;
        }
        Ok(())
    }

    /// Writes one path through a temporary file and a rename.
    ///
    /// A tree tells only whether a file can be run. Who else may read or change it
    /// is as it was: from the file being replaced, or from `recorded`.
    fn write_path(
        &self,
        path: &str,
        mode: &str,
        bytes: &[u8],
        #[cfg(unix)] recorded: Option<u32>,
    ) -> Result<()> {
        let destination = self.workspace.join(path);
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let name = destination.file_name().unwrap_or("file");
        let temporary = destination.with_file_name(format!(".{name}.rune-restore"));
        let _ = std::fs::remove_file(&temporary);
        if mode == "120000" {
            #[cfg(unix)]
            std::os::unix::fs::symlink(String::from_utf8_lossy(bytes).as_ref(), &temporary)?;
            #[cfg(windows)]
            {
                let to = String::from_utf8_lossy(bytes).replace('/', "\\");
                let folder = destination.parent().unwrap_or(&destination);
                if folder.join(&to).is_dir() {
                    std::os::windows::fs::symlink_dir(&to, &temporary)?;
                } else {
                    std::os::windows::fs::symlink_file(&to, &temporary)?;
                }
            }
            #[cfg(not(any(unix, windows)))]
            std::fs::write(&temporary, bytes)?;
        } else {
            #[cfg(unix)]
            modes::write(&temporary, &destination, recorded, mode == "100755", bytes)?;
            #[cfg(not(unix))]
            {
                std::fs::write(&temporary, bytes)?;
                // The one mark a file has here for who may change it.
                if let Ok(meta) = std::fs::symlink_metadata(&destination)
                    && meta.permissions().readonly()
                {
                    std::fs::set_permissions(&temporary, meta.permissions())?;
                }
            }
        }
        paths::move_into_place(&temporary, &destination).map_err(|error| {
            let _ = std::fs::remove_file(&temporary);
            error.into()
        })
    }

    /// Removes one path, then the directories it leaves empty, up to the workspace.
    fn remove_path(&self, path: &str) -> Result<()> {
        let destination = self.workspace.join(path);
        if std::fs::symlink_metadata(&destination).is_ok_and(|meta| meta.is_dir()) {
            return Ok(());
        }
        match std::fs::remove_file(&destination) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let mut directory = destination.parent();
        while let Some(current) = directory {
            if current == self.workspace || !current.starts_with(&self.workspace) {
                break;
            }
            if std::fs::remove_dir(current).is_err() {
                break;
            }
            directory = current.parent();
        }
        Ok(())
    }

    /// Size in bytes of the shadow directory.
    pub fn size(&self) -> u64 {
        directory_size(self.git_dir.as_std_path())
    }

    /// Removes the checkpoints of other sessions until the store is no larger than `cap`.
    ///
    /// Sessions whose folder is gone go first, then the oldest by their latest
    /// checkpoint. The ref of `current` is never removed.
    pub fn enforce_cap(&self, current: &str, cap: u64) -> Result<()> {
        if self.size() <= cap {
            return Ok(());
        }
        // What another session is storing right now belongs to no checkpoint yet.
        let _lock = self.lock();
        let listed = self.git(
            &[
                "for-each-ref",
                "--sort=committerdate",
                "--format=%(refname)",
                "refs/rune/",
            ],
            DEFAULT_DEADLINE,
        )?;
        let own = format!("refs/rune/{current}");
        let mut candidates: Vec<(bool, String)> = String::from_utf8_lossy(&listed)
            .lines()
            .map(str::trim)
            .filter(|reference| !reference.is_empty() && *reference != own)
            .map(|reference| {
                let session = reference.trim_start_matches("refs/rune/");
                (self.sessions.join(session).is_dir(), reference.to_owned())
            })
            .collect();
        // A stable sort keeps the age order within each group.
        rune_core::sort::by_key(&mut candidates, |(exists, _)| *exists);
        for (_, reference) in candidates {
            self.git(&["update-ref", "-d", &reference], DEFAULT_DEADLINE)?;
            self.git(
                &["reflog", "expire", "--expire=now", "--all"],
                DEFAULT_DEADLINE,
            )?;
            self.git(&["gc", "--prune=now", "--quiet"], GC_DEADLINE)?;
            if self.size() <= cap {
                break;
            }
        }
        Ok(())
    }

    /// The commit a session ref names, or None when the ref does not exist.
    fn parent(&self, reference: &str) -> Result<Option<String>> {
        match self.snapshot_git(
            &["rev-parse", "--verify", "--quiet", reference],
            DEFAULT_DEADLINE,
        ) {
            Ok(output) => Ok(Some(trimmed(&output))),
            Err(failure) if failure.exit == Some(1) => Ok(None),
            Err(failure) => Err(failure.error),
        }
    }

    /// The workspace repository's own exclude rules, when it has any.
    fn base_excludes(&self) -> String {
        rune_core::git_index::Repository::find(&self.workspace)
            .and_then(|found| std::fs::read(found.common.join("info").join("exclude")).ok())
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default()
    }

    /// Writes the exclude file: the base rules, then one anchored line per path.
    fn write_excludes(&self, base: &str, skipped: &[String]) -> Result<()> {
        let mut contents = base.to_owned();
        if !contents.is_empty() && !contents.ends_with('\n') {
            contents.push('\n');
        }
        for path in skipped {
            contents.push('/');
            for character in path.chars() {
                if matches!(character, '\\' | '*' | '?' | '[' | '!' | '#') {
                    contents.push('\\');
                }
                contents.push(character);
            }
            contents.push('\n');
        }
        paths::write_private(&self.exclude, &contents)
    }

    /// Runs a git command of a snapshot, which also reads the exclude file.
    fn snapshot_git(&self, args: &[&str], timeout: Duration) -> GitResult {
        self.snapshot_git_with(args, None, None, timeout)
    }

    /// [`Self::snapshot_git`] with a folder of objects lent to it, and with what
    /// writes the input it reads.
    fn snapshot_git_with(
        &self,
        args: &[&str],
        objects: Option<&Utf8Path>,
        feed: Option<&Feed<'_>>,
        timeout: Duration,
    ) -> GitResult {
        let excludes = format!("core.excludesFile={}", self.exclude);
        let mut arguments = vec!["-c", excludes.as_str()];
        arguments.extend_from_slice(args);
        let name = args
            .iter()
            .skip_while(|arg| **arg == "-c" || arg.contains('='));
        let mut environment = environment(Some(&self.index));
        if let Some(objects) = objects {
            // One that writes needs the store as well, and looks there first for each
            // object. One that only reads is spared that.
            let place = if args.contains(&"cat-file") {
                "GIT_OBJECT_DIRECTORY"
            } else {
                "GIT_ALTERNATE_OBJECT_DIRECTORIES"
            };
            environment.insert(place.to_owned(), objects.to_string());
        }
        run_git_named(
            &self.argv(&arguments),
            name.copied().next().unwrap_or("git"),
            &self.work_tree,
            &environment,
            timeout,
            feed,
        )
    }

    /// Runs git against the shadow and the workspace.
    fn git(&self, args: &[&str], timeout: Duration) -> Result<Vec<u8>> {
        self.git_status(args, args.first().copied().unwrap_or("git"), timeout)
            .map_err(|failure| failure.error)
    }

    /// Runs git against the shadow and the workspace, keeping the exit code of a failure.
    fn git_status(&self, args: &[&str], name: &str, timeout: Duration) -> GitResult {
        run_git_named(
            &self.argv(args),
            name,
            &self.work_tree,
            &environment(Some(&self.index)),
            timeout,
            None,
        )
    }

    /// The arguments of a git command on the shadow and the workspace.
    fn argv(&self, args: &[&str]) -> Vec<String> {
        let hooks = format!("core.hooksPath={}", self.hooks_dir());
        let mut argv = vec![
            format!("--git-dir={}", self.git_dir),
            format!("--work-tree={}", self.work_tree),
            "-c".to_owned(),
            hooks,
            "-c".to_owned(),
            "core.fsmonitor=false".to_owned(),
            "-c".to_owned(),
            FILE_CACHE.to_owned(),
            "-c".to_owned(),
            "gc.auto=0".to_owned(),
            "-c".to_owned(),
            // Without it git for Windows passes over a file with a path of more than
            // 259 characters, and only warns.
            "core.longpaths=true".to_owned(),
            "-c".to_owned(),
            format!("core.sharedRepository={PRIVATE_SHARING}"),
        ];
        argv.extend(args.iter().map(|arg| (*arg).to_owned()));
        argv
    }

    fn hooks_dir(&self) -> Utf8PathBuf {
        self.git_dir.join("no-hooks")
    }

    /// Takes group and other access off a store made before stores were
    /// private, once: a store that records the private sharing is left alone.
    fn make_private(&self) -> Result<()> {
        // The store's own file, not the override every git call carries.
        let shared = run_git(
            &[
                "config".to_owned(),
                "--file".to_owned(),
                self.git_dir.join("config").to_string(),
                "--get".to_owned(),
                "core.sharedRepository".to_owned(),
            ],
            &self.work_tree,
            &environment(None),
            DEFAULT_DEADLINE,
        )
        .unwrap_or_default();
        if String::from_utf8_lossy(&shared).trim() == PRIVATE_SHARING {
            return Ok(());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mut stack = vec![self.git_dir.clone()];
            while let Some(dir) = stack.pop() {
                for entry in std::fs::read_dir(&dir)? {
                    let path = entry?.path();
                    let metadata = std::fs::symlink_metadata(&path)?;
                    if metadata.file_type().is_symlink() {
                        continue;
                    }
                    let mode = metadata.permissions().mode();
                    if mode & 0o077 != 0 {
                        std::fs::set_permissions(
                            &path,
                            std::fs::Permissions::from_mode(mode & 0o700),
                        )?;
                    }
                    if metadata.is_dir()
                        && let Ok(path) = Utf8PathBuf::from_path_buf(path)
                    {
                        stack.push(path);
                    }
                }
            }
        }
        self.git(
            &["config", "core.sharedRepository", PRIVATE_SHARING],
            DEFAULT_DEADLINE,
        )?;
        Ok(())
    }
}

/// A file as a snapshot holds it.
#[derive(Clone, Copy)]
struct Stored<'a> {
    mode: &'a str,
    object: &'a str,
    size: usize,
}

/// Is given the path, the entry and the content of each file read from the store.
type Reader<'a> = dyn FnMut(&str, Stored<'_>, &[u8]) -> Result<()> + 'a;

/// The files in what [`Shadow::list`] returned.
fn stored(listed: &[u8]) -> impl Iterator<Item = (&str, Stored<'_>)> {
    listed.split(|byte| *byte == 0).filter_map(|entry| {
        // `<mode> <type> <id> <size>\t<path>`, the size padded with spaces.
        let (meta, path) = std::str::from_utf8(entry).ok()?.split_once('\t')?;
        let mut fields = meta.split_ascii_whitespace();
        let (mode, _, object, size) = (
            fields.next()?,
            fields.next()?,
            fields.next()?,
            fields.next()?,
        );
        let size = size.parse().unwrap_or_default();
        Some((path, Stored { mode, object, size }))
    })
}

/// Paths as git reads them from its input, a zero byte after each.
fn separated(paths: &[String]) -> Vec<u8> {
    let bytes = paths.iter().flat_map(|path| [path.as_bytes(), b"\0"]);
    bytes.flatten().copied().collect()
}

/// Most bytes of files read from the store with one git.
const READ_AT_ONCE: usize = 32 * 1024 * 1024;

/// Most bytes read to compare files with a snapshot.
pub const COMPARED_BYTES: u64 = 256 * 1024 * 1024;

/// The id git gives a file with this content, by which a snapshot knows it.
#[must_use]
pub fn blob_id(bytes: &[u8]) -> String {
    let mut hasher = sha1::Sha1::new();
    hasher.update(format!("blob {}\0", bytes.len()));
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .fold(String::with_capacity(40), |mut id, byte| {
            let _ = write!(id, "{byte:02x}");
            id
        })
}

/// How the checkpoint store is shared: with the user alone.
const PRIVATE_SHARING: &str = "0600";

/// A failed git command: the error, and the exit code when it exited.
#[derive(Debug)]
pub(crate) struct GitFailure {
    pub(crate) error: RuneError,
    pub(crate) exit: Option<i32>,
}

pub(crate) type GitResult = std::result::Result<Vec<u8>, GitFailure>;

impl From<GitFailure> for RuneError {
    fn from(failure: GitFailure) -> Self {
        failure.error
    }
}

impl From<RuneError> for GitFailure {
    fn from(error: RuneError) -> Self {
        Self { error, exit: None }
    }
}

/// Removes a session's checkpoints from its workspace's store.
pub fn remove_session(paths: &Paths, workspace: &Utf8Path, session: &str) -> Result<()> {
    let shadow = Shadow::at(paths, rune_policy::trust::canonical_workspace(workspace));
    if !shadow.git_dir.join(WORKSPACE_FILE).is_file() {
        return Ok(());
    }
    shadow.git(
        &["update-ref", "-d", &format!("refs/rune/{session}")],
        DEFAULT_DEADLINE,
    )?;
    Ok(())
}

/// The files the last snapshot in a store holds, by their paths from the workspace on.
/// Whoever writes one replaces the list at once, so it can be read at any time.
#[must_use]
pub fn stored_names(git_dir: &Utf8Path) -> SortedSet<String> {
    let index = std::fs::read(git_dir.join(INDEX_FILE)).ok();
    let entries = index.and_then(|bytes| rune_core::git_index::parse(&bytes, 20));
    let files = entries.into_iter().flatten();
    let files = files.filter(|entry| entry.mode() != rune_core::git_index::SUBMODULE);
    files.map(|entry| entry.path).collect()
}

/// Size in bytes of a workspace's checkpoint store, or None when it has none.
pub fn store_size(paths: &Paths, workspace: &Utf8Path) -> Option<u64> {
    let shadow = Shadow::at(paths, rune_policy::trust::canonical_workspace(workspace));
    shadow
        .git_dir
        .join(WORKSPACE_FILE)
        .is_file()
        .then(|| shadow.size())
}

/// Whether links can be made in this folder, which Windows lets only some users do.
fn makes_links(folder: &Utf8Path) -> bool {
    let tried = folder.join("rune-link");
    #[cfg(windows)]
    let made = std::os::windows::fs::symlink_file("rune", &tried);
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink("rune", &tried);
    #[cfg(not(any(windows, unix)))]
    let made = std::fs::write(&tried, "");
    let _ = std::fs::remove_file(&tried);
    made.is_ok()
}

fn restore_note(git_dir: &Utf8Path, session: &str) -> Utf8PathBuf {
    git_dir.join(format!("rune-restoring-{session}"))
}

/// The shadow directory of a canonical workspace path.
fn shadow_dir(paths: &Paths, workspace: &Utf8Path) -> Utf8PathBuf {
    let digest = Sha256::digest(workspace.as_str().as_bytes());
    let mut key = String::with_capacity(16);
    for byte in digest.iter().take(8) {
        let _ = write!(key, "{byte:02x}");
    }
    paths.state_root.join(CHECKPOINTS_DIR).join(key)
}

/// True when a path component opens a `.git` directory on this platform.
///
/// Windows also opens `.git` for a name with trailing dots or spaces, for its
/// short name `GIT~1`, and for a name followed by a stream (`.git::$DATA`), so
/// those are refused too, as git itself does there.
#[must_use]
pub fn names_git_directory(name: &str) -> bool {
    names_git_directory_on(name, cfg!(windows))
}

fn names_git_directory_on(name: &str, windows: bool) -> bool {
    if name.eq_ignore_ascii_case(".git") {
        return true;
    }
    if !windows {
        return false;
    }
    let name = name.split(':').next().unwrap_or(name);
    let name = name.trim_end_matches(['.', ' ']);
    name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case("git~1")
}

/// A path spelled the way git accepts it. Git for Windows refuses the `\\?\`
/// form a canonical path has there, so the plain spelling is used whenever it
/// names the same directory.
pub(crate) fn for_git(path: Utf8PathBuf) -> Utf8PathBuf {
    if cfg!(windows) {
        paths::plain_spelling(path.as_str()).map_or(path, Utf8PathBuf::from)
    } else {
        path
    }
}

/// The nearest directory from the workspace upward that contains `.git`.
fn git_root(workspace: &Utf8Path) -> Option<&Utf8Path> {
    workspace.ancestors().find(|dir| dir.join(".git").exists())
}

/// True when `git --version` starts and exits successfully.
fn git_available(workspace: &Utf8Path) -> bool {
    run_git(
        &["--version".to_owned()],
        workspace,
        &environment(None),
        DEFAULT_DEADLINE,
    )
    .is_ok()
}

/// Lets git on Windows ask for the files of a folder at once. Its installer sets
/// this for the machine, and those settings are not read here. Without it, looking
/// over 100,000 files takes 2.8 s in place of 0.2. Other systems do not know it.
const FILE_CACHE: &str = "core.fscache=true";

/// The whole environment a git command gets.
fn environment(index: Option<&Utf8Path>) -> SortedMap<String, String> {
    let mut environment = SortedMap::new();
    let inherited: &[&str] = if cfg!(windows) {
        &["PATH", "SystemRoot", "TEMP"]
    } else {
        &["PATH"]
    };
    for name in inherited {
        if let Some(value) = std::env::var_os(name).and_then(|value| value.into_string().ok()) {
            environment.insert((*name).to_owned(), value);
        }
    }
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let fixed = [
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_CONFIG_GLOBAL", null),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_OPTIONAL_LOCKS", "0"),
        ("LC_ALL", "C"),
        ("GIT_AUTHOR_NAME", "rune"),
        ("GIT_AUTHOR_EMAIL", "rune@localhost"),
        ("GIT_COMMITTER_NAME", "rune"),
        ("GIT_COMMITTER_EMAIL", "rune@localhost"),
    ];
    for (name, value) in fixed {
        environment.insert(name.to_owned(), value.to_owned());
    }
    if let Some(index) = index {
        environment.insert("GIT_INDEX_FILE".to_owned(), index.to_string());
    }
    environment
}

/// Runs git with these arguments, naming the command by its first argument.
fn run_git(
    args: &[String],
    cwd: &Utf8Path,
    environment: &SortedMap<String, String>,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let name = args.first().map_or("git", String::as_str).to_owned();
    run_git_named(args, &name, cwd, environment, timeout, None).map_err(|failure| failure.error)
}

/// Writes what a git command reads.
type Feed<'a> = dyn Fn(&Process) -> Result<()> + 'a;

/// Runs git under a deadline and returns its standard output.
pub(crate) fn run_git_named(
    args: &[String],
    name: &str,
    cwd: &Utf8Path,
    environment: &SortedMap<String, String>,
    timeout: Duration,
    feed: Option<&Feed<'_>>,
) -> GitResult {
    #[cfg(test)]
    tests::STARTED.with(|started| started.set(started.get().saturating_add(1)));
    let mut argv = vec!["git".to_owned()];
    argv.extend_from_slice(args);
    let started = Instant::now();
    let process = Process::start_argv(
        &argv,
        Some(cwd.as_std_path()),
        MAX_OUTPUT_BYTES,
        environment,
        if feed.is_some() {
            Input::Piped
        } else {
            Input::Closed
        },
    )
    .map_err(RuneError::from)?;
    if let Some(feed) = feed {
        // A git that ended early says why itself, below.
        let _ = feed(&process);
        process.close_input();
    }
    let exit = loop {
        if let Some(exit) = process.exit() {
            break exit;
        }
        if started.elapsed() >= timeout {
            return Err(RuneError::new(
                ErrorCode::LimitExceeded,
                format!("git {name} did not finish in {} s", timeout.as_secs()),
            )
            .into());
        }
        std::thread::sleep(POLL_INTERVAL);
    };
    process.drain_output(Duration::from_millis(250));
    if !exit.is_success() {
        let stderr = process.stderr().since(0).bytes;
        let stderr = String::from_utf8_lossy(&stderr);
        let line = stderr.lines().next().unwrap_or_default().trim();
        return Err(GitFailure {
            error: RuneError::new(ErrorCode::Internal, format!("git {name} failed: {line}")),
            exit: exit.status(),
        });
    }
    let stdout = process.stdout().since(0);
    if stdout.produced > MAX_OUTPUT_BYTES as u64 {
        return Err(RuneError::new(
            ErrorCode::TooLarge,
            format!("git {name} output exceeds {MAX_OUTPUT_BYTES} bytes"),
        )
        .into());
    }
    Ok(stdout.bytes)
}

pub(crate) fn trimmed(output: &[u8]) -> String {
    String::from_utf8_lossy(output).trim().to_owned()
}

/// Sums the sizes of the files under a directory, without following symlinks.
fn directory_size(directory: &std::path::Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return 0;
    };
    let mut total = 0_u64;
    for entry in entries.flatten() {
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if meta.is_dir() {
            total = total.saturating_add(directory_size(&entry.path()));
        } else {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn names(shadow: &Shadow, tree: &str) -> Vec<String> {
        let output = std::process::Command::new("git")
            .arg(format!("--git-dir={}", shadow.git_dir))
            .args(["ls-tree", "-r", "--name-only", tree])
            .output()
            .expect("ls-tree");
        assert!(output.status.success());
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Read together, whatever the number of spans: a session of a hundred turns
    /// would otherwise start git hundreds of times to be reviewed.
    /// Git for Windows passes over a path of 260 characters unless it is told otherwise.
    #[test]
    fn a_file_far_down_is_in_a_snapshot() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let shadow = open(&fixture);
        let folder = (0..6).fold(shadow.workspace.clone(), |folder, _| {
            folder.join("d".repeat(40))
        });
        std::fs::create_dir_all(&folder).expect("folders");
        std::fs::write(folder.join("deep.txt"), "one\n").expect("file");
        let (tree, skipped) = shadow.stage().expect("staged");
        assert_eq!(skipped, [""; 0]);
        let listed = shadow.list(&tree, &[]).expect("listed");
        assert!(stored(&listed).any(|(path, _)| path.ends_with("/deep.txt")));
        std::fs::write(folder.join("deep.txt"), "two\n").expect("file");
        let (now, _) = shadow.stage().expect("staged");
        assert_eq!(shadow.restore(&now, &tree).expect("restored").len(), 1);
        let text = std::fs::read_to_string(folder.join("deep.txt")).expect("read");
        assert_eq!(text, "one\n");
    }

    /// Windows moves nothing over a file that may not be written, and one that was put
    /// back lost the mark.
    #[test]
    fn a_file_that_may_not_be_changed_comes_back_as_such() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let shadow = open(&fixture);
        let path = fixture.workspace.join("a.txt");
        let close = |closed: bool| {
            let mut permissions = std::fs::metadata(&path).expect("there").permissions();
            #[cfg(unix)]
            std::os::unix::fs::PermissionsExt::set_mode(
                &mut permissions,
                if closed { 0o444 } else { 0o644 },
            );
            #[cfg(not(unix))]
            permissions.set_readonly(closed);
            std::fs::set_permissions(&path, permissions).expect("permissions");
        };
        close(true);
        let (before, _) = shadow.stage().expect("staged");
        close(false);
        std::fs::write(&path, "changed\n").expect("file");
        close(true);
        let (now, _) = shadow.stage().expect("staged");
        assert_eq!(shadow.restore(&now, &before).expect("restored").len(), 1);
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "a\n");
        assert!(
            std::fs::metadata(&path)
                .expect("there")
                .permissions()
                .readonly()
        );
        close(false);
    }

    /// A text file with the target of the link was written in its place.
    #[test]
    fn a_link_is_made_again_or_named_and_never_becomes_a_file() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let shadow = open(&fixture);
        let (now, _) = shadow.stage().expect("staged");
        let id = "0".repeat(40);
        let listed = shadow.list(&now, &[]).expect("listed");
        let object = stored(&listed)
            .next()
            .map_or(id.as_str(), |(_, stored)| stored.object);
        // The content of a.txt stands for where it led.
        let link = Entry {
            mode: "120000".to_owned(),
            object: object.to_owned(),
        };
        let files = [("ln", Some(&link))].into_iter().collect();
        let with_link = shadow.with_files(&now, &files).expect("a tree");
        let changes = shadow.restore(&now, &with_link).expect("restored");
        assert_eq!(changes.len(), 1);
        let made = std::fs::symlink_metadata(fixture.workspace.join("ln"));
        if changes[0].kind == ChangeKind::Link {
            assert!(cfg!(windows) && made.is_err());
            let line = changes[0].reversed().undo_line(true);
            assert!(line.starts_with("not restored: ln (a link"), "{line}");
        } else {
            assert!(made.expect("there").is_symlink());
        }
    }

    #[test]
    fn the_files_of_many_spans_are_told_apart() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let shadow = open(&fixture);
        let write = |name: &str, text: &str| {
            std::fs::write(fixture.workspace.join(name), text).expect("write");
        };
        let taken = |message: &str| shadow.snapshot("s1", message).expect("snapshot");
        let first = taken("one");
        write("a.txt", "b\n");
        write("with space \u{e9}.txt", "new\n");
        let second = taken("two");
        std::fs::remove_file(fixture.workspace.join("a.txt")).expect("remove");
        let third = taken("three");
        let span = |from: &str, to: &str| (from.to_owned(), to.to_owned());
        let started = STARTED.with(std::cell::Cell::get);
        let touched = shadow
            .touched(&[
                span(&first.tree, &second.tree),
                span(&second.tree, &second.tree),
                // A commit stands for its tree.
                span(&second.commit, &third.tree),
                span(&third.tree, &third.commit),
            ])
            .expect("touched");
        assert_eq!(STARTED.with(std::cell::Cell::get) - started, 2);
        let names: Vec<Vec<&str>> = touched
            .iter()
            .map(|files| files.iter().map(|file| file.path.as_str()).collect())
            .collect();
        let nothing: Vec<&str> = Vec::new();
        assert_eq!(names[0], ["a.txt", "with space \u{e9}.txt"]);
        assert_eq!(names[1..], [nothing.clone(), vec!["a.txt"], nothing]);
        assert!(shadow.touched(&[]).expect("no spans").is_empty());
        assert_eq!(touched[0][1].before, None);
        assert_eq!(touched[2][0].after, None);

        let object = |file: &Option<Entry>| file.as_ref().expect("an entry").object.clone();
        let (a, new) = (object(&touched[2][0].before), object(&touched[0][1].after));
        let none = "0".repeat(a.len());
        let held = shadow.contents(&[&a, &none, &new], 3).expect("contents");
        assert_eq!(held.get(&a), Some(&Ok(b"b\n".to_vec())));
        assert_eq!(held.get(&new), Some(&Err(4)));
        assert_eq!(held.len(), 2);
    }

    /// A log a snapshot left out for its size looked like a new file once it was
    /// cut short, and one that a turn made was not told of at all.
    #[test]
    fn a_large_file_is_told_where_it_comes_and_where_it_shrinks() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let shadow = open(&fixture);
        let write = |name: &str, bytes: usize| {
            std::fs::write(fixture.workspace.join(name), vec![b'x'; bytes]).expect("write");
        };
        let taken = |message: &str| shadow.snapshot("s1", message).expect("snapshot").tree;
        let large = usize::try_from(LARGE_FILE_BYTES).expect("size") + 1;
        write("old.log", large);
        let first = taken("one");
        write("old.log", 2);
        write("made.bin", large);
        let second = taken("two");
        let touched = shadow.touched(&[(first, second)]).expect("touched");
        let told: Vec<(&str, bool, bool)> = touched[0]
            .iter()
            .map(|file| (file.path.as_str(), file.was_large, file.after.is_some()))
            .collect();
        assert_eq!(told, [("old.log", true, true), ("made.bin", false, false)]);
    }

    #[test]
    fn a_command_made_file_is_captured() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let shadow = open(&fixture);
        let first = shadow.snapshot("s1", "turn 1 start").expect("snapshot");
        let status = std::process::Command::new("sh")
            .args(["-c", "echo x > made-by-command"])
            .current_dir(&fixture.workspace)
            .status()
            .expect("sh");
        assert!(status.success());
        let second = shadow.snapshot("s1", "turn 1 end").expect("snapshot");
        assert!(names(&shadow, &second.tree).contains(&"made-by-command".to_owned()));
        assert!(!names(&shadow, &first.tree).contains(&"made-by-command".to_owned()));
        assert_eq!(first.parent, None);
        assert_eq!(second.parent.as_deref(), Some(first.commit.as_str()));
        eprintln!("shadow size: {} bytes", shadow.size());
    }

    #[test]
    fn a_few_files_are_put_back_without_listing_the_rest() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let names = ["b*.txt", "bc.txt", "deep/er/d.txt"];
        // Windows has no such name.
        let names = &names[usize::from(cfg!(windows))..];
        std::fs::create_dir_all(fixture.workspace.join("deep/er")).expect("folder");
        for name in names {
            std::fs::write(
                fixture.workspace.join(name),
                "before
",
            )
            .expect("file");
        }
        let shadow = open(&fixture);
        let first = shadow.snapshot("s1", "turn 1 start").expect("snapshot");
        for name in names {
            let listed = shadow.list(&first.tree, &[name]).expect("listed");
            let found: Vec<&str> = stored(&listed).map(|(path, _)| path).collect();
            assert_eq!(found, [*name]);
            std::fs::write(
                fixture.workspace.join(name),
                "after
",
            )
            .expect("file");
        }
        let second = shadow.snapshot("s1", "turn 1 end").expect("snapshot");
        shadow.restore(&second.tree, &first.tree).expect("restored");
        for name in names {
            let text = std::fs::read_to_string(fixture.workspace.join(name)).expect("file");
            assert_eq!(
                text,
                "before
",
                "{name}"
            );
        }
        // No names: every file.
        let all = shadow.list(&first.tree, &[]).expect("listed");
        assert_eq!(stored(&all).count(), names.len() + 1);
    }

    #[test]
    fn git_looks_at_a_folder_at_once_on_windows() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let shadow = open(&fixture);
        let answer = shadow
            .git(&["config", "--get", "core.fscache"], DEFAULT_DEADLINE)
            .expect("asked");
        assert_eq!(
            answer,
            b"true
"
        );
    }

    #[test]
    fn an_ignored_file_is_not_captured() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        std::fs::write(fixture.workspace.join(".gitignore"), "build/\n").expect("ignore");
        std::fs::create_dir(fixture.workspace.join("build")).expect("build");
        std::fs::write(fixture.workspace.join("build/out"), "o").expect("out");
        let shadow = open(&fixture);
        let snapshot = shadow.snapshot("s1", "turn 1 start").expect("snapshot");
        let listed = names(&shadow, &snapshot.tree);
        assert!(listed.contains(&".gitignore".to_owned()), "{listed:?}");
        assert!(
            !listed.iter().any(|name| name.starts_with("build/")),
            "{listed:?}"
        );
    }

    #[test]
    fn large_untracked_files_are_skipped_and_listed() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        std::fs::write(
            fixture.workspace.join("big.bin"),
            vec![7_u8; 3 * 1024 * 1024],
        )
        .expect("big");
        std::fs::write(fixture.workspace.join("small.bin"), vec![7_u8; 1024 * 1024])
            .expect("small");
        let shadow = open(&fixture);
        let snapshot = shadow.snapshot("s1", "turn 1 start").expect("snapshot");
        assert_eq!(snapshot.skipped, vec!["big.bin".to_owned()]);
        let listed = names(&shadow, &snapshot.tree);
        assert!(!listed.contains(&"big.bin".to_owned()), "{listed:?}");
        assert!(listed.contains(&"small.bin".to_owned()), "{listed:?}");
    }

    #[test]
    fn the_real_repository_is_untouched() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        std::fs::write(fixture.workspace.join("a.txt"), "changed\n").expect("edit");
        std::fs::write(fixture.workspace.join("new.txt"), "new\n").expect("new");
        let record = || {
            (
                real_git(&fixture.workspace, &["status", "--porcelain=v2"]),
                std::fs::read(fixture.workspace.join(".git/index")).expect("index"),
                real_git(&fixture.workspace, &["for-each-ref"]),
            )
        };
        let before = record();
        let shadow = open(&fixture);
        shadow.snapshot("s1", "turn 1 start").expect("snapshot");
        std::fs::write(fixture.workspace.join("a.txt"), "again\n").expect("edit");
        std::fs::write(fixture.workspace.join("new.txt"), "newer\n").expect("edit");
        let after_edit = record();
        shadow.snapshot("s1", "turn 1 end").expect("snapshot");
        let after = record();
        assert_eq!(after.1, before.1, "the index changed");
        assert_eq!(after.2, before.2, "the refs changed");
        assert_eq!(after.0, after_edit.0, "the status changed");
        assert_eq!(after_edit.1, before.1, "the index changed");
    }

    #[test]
    fn hooks_in_the_real_repository_never_run() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let marker = fixture.workspace.join("hook-ran");
        // Git for Windows runs a hook through its own sh, with no executable bit.
        let marker_text = marker.as_str().replace('\\', "/");
        for hook in ["pre-commit", "post-index-change"] {
            let path = fixture.workspace.join(".git/hooks").join(hook);
            std::fs::write(&path, format!("#!/bin/sh\ntouch '{marker_text}'\n")).expect("hook");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                    .expect("mode");
            }
        }
        std::fs::write(fixture.workspace.join("b.txt"), "b\n").expect("file");
        let shadow = open(&fixture);
        shadow.snapshot("s1", "turn 1 start").expect("snapshot");
        assert!(!marker.exists(), "a hook of the real repository ran");
    }

    #[test]
    fn no_repository_means_no_shadow() {
        if !git_present() {
            return;
        }
        let root = tempfile::tempdir().expect("tempdir");
        let base = Utf8PathBuf::from_path_buf(root.path().canonicalize().expect("canonical"))
            .expect("utf8");
        let workspace = base.join("plain");
        std::fs::create_dir(&workspace).expect("workspace");
        let paths = Paths {
            config_root: base.join("config"),
            state_root: base.join("state"),
            data_root: base.join("data"),
        };
        assert!(Shadow::open(&paths, &workspace).expect("open").is_none());
        assert!(!paths.state_root.join(CHECKPOINTS_DIR).exists());
    }

    #[test]
    fn a_nested_repository_is_not_entered() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let nested = fixture.workspace.join("vendor/lib");
        std::fs::create_dir_all(&nested).expect("nested");
        real_git(&nested, &["init", "-q"]);
        std::fs::write(nested.join("inner.txt"), "inner\n").expect("file");
        real_git(&nested, &["add", "-A"]);
        real_git(&nested, &["commit", "-qm", "inner"]);
        let shadow = open(&fixture);
        let snapshot = shadow.snapshot("s1", "turn 1 start").expect("snapshot");
        let output = std::process::Command::new("git")
            .arg(format!("--git-dir={}", shadow.git_dir))
            .args(["ls-tree", "-r", &snapshot.tree])
            .output()
            .expect("ls-tree");
        let listing = String::from_utf8_lossy(&output.stdout);
        assert!(
            listing
                .lines()
                .any(|line| line.starts_with("160000 commit ") && line.ends_with("\tvendor/lib")),
            "{listing}"
        );
        assert!(!listing.contains("vendor/lib/"), "{listing}");
    }

    /// Bytes that do not compress, so each file grows the store by about its size.
    fn noise(seed: u64, len: usize) -> Vec<u8> {
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()[0]
            })
            .collect()
    }

    /// Snapshots the workspace for `session` holding only its own large file.
    /// Waits first so each session's checkpoint has a later commit time.
    fn snapshot_alone(fixture: &Fixture, shadow: &Shadow, session: &str, seed: u64) {
        std::thread::sleep(Duration::from_millis(1100));
        for entry in std::fs::read_dir(&fixture.workspace).expect("workspace") {
            let path = entry.expect("entry").path();
            if path.extension().is_some_and(|extension| extension == "bin") {
                std::fs::remove_file(path).expect("remove");
            }
        }
        std::fs::write(
            fixture.workspace.join(format!("{session}.bin")),
            noise(seed, 512 * 1024),
        )
        .expect("file");
        shadow.snapshot(session, "turn 1 end").expect("snapshot");
    }

    fn references(shadow: &Shadow) -> Vec<String> {
        let listed = shadow
            .git(
                &["for-each-ref", "--format=%(refname)", "refs/rune/"],
                DEFAULT_DEADLINE,
            )
            .expect("refs");
        String::from_utf8_lossy(&listed)
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn the_cap_removes_the_oldest_sessions_first() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let shadow = open(&fixture);
        for session in ["oldest", "middle", "current"] {
            std::fs::create_dir_all(fixture.paths.sessions_dir().join(session)).expect("dir");
        }
        snapshot_alone(&fixture, &shadow, "oldest", 1);
        snapshot_alone(&fixture, &shadow, "middle", 2);
        let cap = shadow.size() + 256 * 1024;
        snapshot_alone(&fixture, &shadow, "current", 3);
        assert!(shadow.size() > cap);

        shadow.enforce_cap("current", cap).expect("cap");
        assert!(shadow.size() <= cap, "{} > {cap}", shadow.size());
        assert_eq!(
            references(&shadow),
            vec![
                "refs/rune/current".to_owned(),
                "refs/rune/middle".to_owned()
            ]
        );
        // Only the current session is never removed, however small the cap.
        shadow.enforce_cap("current", 0).expect("cap");
        assert_eq!(references(&shadow), vec!["refs/rune/current".to_owned()]);
        assert_eq!(
            store_size(&fixture.paths, &fixture.workspace),
            Some(shadow.size())
        );
    }

    #[test]
    fn refs_of_removed_sessions_are_deleted_first() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let shadow = open(&fixture);
        for session in ["kept", "current"] {
            std::fs::create_dir_all(fixture.paths.sessions_dir().join(session)).expect("dir");
        }
        snapshot_alone(&fixture, &shadow, "kept", 1);
        snapshot_alone(&fixture, &shadow, "gone", 2);
        let cap = shadow.size() + 256 * 1024;
        snapshot_alone(&fixture, &shadow, "current", 3);

        shadow.enforce_cap("current", cap).expect("cap");
        assert_eq!(
            references(&shadow),
            vec!["refs/rune/current".to_owned(), "refs/rune/kept".to_owned()]
        );
        remove_session(&fixture.paths, &fixture.workspace, "kept").expect("remove");
        assert_eq!(references(&shadow), vec!["refs/rune/current".to_owned()]);
    }

    #[test]
    fn restore_writes_only_changed_paths() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let shadow = open(&fixture);
        let kept = fixture.workspace.join("kept.txt");
        std::fs::write(&kept, "kept\n").expect("file");
        let before = shadow.snapshot("s", "turn 1 start").expect("snapshot");
        std::fs::write(fixture.workspace.join("a.txt"), "changed\n").expect("edit");
        let after = shadow.snapshot("s", "turn 1 end").expect("snapshot");
        let stamp = std::fs::metadata(&kept)
            .expect("meta")
            .modified()
            .expect("mtime");
        std::thread::sleep(Duration::from_millis(20));

        let changes = shadow.restore(&after.tree, &before.tree).expect("restore");
        assert_eq!(
            changes.iter().map(FileChange::line).collect::<Vec<_>>(),
            vec!["M a.txt +1 -1".to_owned()]
        );
        assert_eq!(
            std::fs::read_to_string(fixture.workspace.join("a.txt")).expect("read"),
            "a\n"
        );
        let unchanged = std::fs::metadata(&kept)
            .expect("meta")
            .modified()
            .expect("mtime");
        assert_eq!(unchanged, stamp);
    }

    #[test]
    fn an_undo_line_says_what_going_back_does() {
        let line = |kind, added, removed, done| {
            FileChange {
                path: "a.txt".to_owned(),
                kind,
                added,
                removed,
            }
            .undo_line(done)
        };
        let some = Some(3);
        let none = Some(0);
        assert_eq!(line(ChangeKind::Added, some, none, false), "delete a.txt");
        assert_eq!(line(ChangeKind::Added, some, none, true), "deleted a.txt");
        assert_eq!(
            line(ChangeKind::Modified, some, Some(1), false),
            "restore a.txt +1 -3"
        );
        assert_eq!(
            line(ChangeKind::Deleted, none, some, true),
            "restored a.txt +3 -0"
        );
        // A binary file has no line counts.
        assert_eq!(
            line(ChangeKind::Modified, None, None, false),
            "restore a.txt"
        );
    }

    thread_local! {
        /// How many times this thread started git.
        pub(super) static STARTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// Starting a program is slow on Windows, so undoing many files must not
    /// start git for each. The contents are what a wrong split would mix up.
    #[test]
    fn many_files_are_put_back_with_a_handful_of_git_commands() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let shadow = open(&fixture);
        let content = |index: usize| match index % 4 {
            0 => Vec::new(),
            1 => format!("{index}\n\n").into_bytes(),
            2 => format!("no line break {index}").into_bytes(),
            _ => vec![0, b'\n', u8::try_from(index).expect("small"), b'\r', b'\n'],
        };
        let file = |index: usize| {
            fixture
                .workspace
                .join(format!("d {}/ö{index}.txt", index % 7))
        };
        for index in 0..60 {
            std::fs::create_dir_all(file(index).parent().expect("folder")).expect("folder");
            std::fs::write(file(index), content(index)).expect("file");
        }
        let before = shadow.snapshot("s", "turn 1 start").expect("snapshot");
        for index in 0..60 {
            if index % 2 == 0 {
                std::fs::remove_file(file(index)).expect("removed");
            } else {
                std::fs::write(file(index), "changed").expect("changed");
            }
        }
        let after = shadow.snapshot("s", "turn 1 end").expect("snapshot");

        let started = STARTED.with(std::cell::Cell::get);
        shadow.restore(&after.tree, &before.tree).expect("restore");
        let started = STARTED.with(std::cell::Cell::get) - started;
        assert!(started <= 6, "{started} git commands for 60 files");
        for index in 0..60 {
            assert_eq!(std::fs::read(file(index)).expect("read"), content(index));
        }
    }

    #[test]
    fn restore_removes_files_the_target_lacks() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let shadow = open(&fixture);
        let before = shadow.snapshot("s", "turn 1 start").expect("snapshot");
        std::fs::create_dir_all(fixture.workspace.join("made/by")).expect("dir");
        std::fs::write(fixture.workspace.join("made/by/command"), "x\n").expect("file");
        let after = shadow.snapshot("s", "turn 1 end").expect("snapshot");

        let changes = shadow.restore(&after.tree, &before.tree).expect("restore");
        assert_eq!(
            changes.iter().map(FileChange::line).collect::<Vec<_>>(),
            vec!["D made/by/command".to_owned()]
        );
        assert!(
            !fixture.workspace.join("made").exists(),
            "empty directories are removed"
        );
        assert!(fixture.workspace.join("a.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn restore_keeps_the_executable_bit() {
        use std::os::unix::fs::PermissionsExt as _;
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let shadow = open(&fixture);
        let script = fixture.workspace.join("run.sh");
        std::fs::write(&script, "#!/bin/sh\necho one\n").expect("file");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("mode");
        let first = shadow.snapshot("s", "turn 1 start").expect("snapshot");
        std::fs::write(&script, "#!/bin/sh\necho two\n").expect("edit");
        let second = shadow.snapshot("s", "turn 1 end").expect("snapshot");

        shadow.restore(&second.tree, &first.tree).expect("undo");
        let mode = std::fs::metadata(&script)
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111, "undo keeps the mode");
        shadow.restore(&first.tree, &second.tree).expect("redo");
        let mode = std::fs::metadata(&script)
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111, "redo keeps the mode");
        assert_eq!(
            std::fs::read_to_string(&script).expect("read"),
            "#!/bin/sh\necho two\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_store_from_before_private_stores_is_tightened_on_open() {
        use std::os::unix::fs::PermissionsExt as _;
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let shadow = open(&fixture);
        shadow.snapshot("s", "turn 1 start").expect("snapshot");
        let config = shadow.git_dir.join("config");
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o644)).expect("mode");
        shadow
            .git(
                &["config", "--unset", "core.sharedRepository"],
                DEFAULT_DEADLINE,
            )
            .expect("unset");
        let reopened = open(&fixture);
        let mode = std::fs::metadata(&config)
            .expect("config")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let shared = real_git(
            &fixture.workspace,
            &[
                "config",
                "--file",
                reopened.git_dir.join("config").as_str(),
                "--get",
                "core.sharedRepository",
            ],
        );
        assert_eq!(String::from_utf8_lossy(&shared).trim(), PRIVATE_SHARING);
    }

    #[test]
    fn unsafe_paths_are_refused_before_writing() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let shadow = open(&fixture);
        for path in [
            "../escape",
            ".git/config",
            "a/../../b",
            "/etc/passwd",
            "sub/.GIT/x",
        ] {
            let error = shadow.check_safe(path).expect_err(path);
            assert_eq!(
                error.message(),
                format!("checkpoint path {path} is not safe to restore")
            );
        }
        #[cfg(windows)]
        for path in [
            "..\\escape",
            "a\\..\\..\\b",
            "C:\\Windows\\x",
            "D:x",
            "\\\\server\\share\\x",
            ".git.\\config",
            ".GIT \\config",
            "GIT~1\\config",
            "sub/.git::$INDEX_ALLOCATION/x",
        ] {
            assert!(shadow.check_safe(path).is_err(), "{path}");
        }
        assert!(shadow.check_safe("src/a.txt").is_ok());
        assert!(shadow.check_safe(".gitignore").is_ok());
        // A directory that is now a link out of the workspace is not written through.
        std::fs::create_dir(fixture.workspace.join("link")).expect("dir");
        std::fs::write(fixture.workspace.join("link/file.txt"), "inside\n").expect("file");
        std::fs::write(fixture.workspace.join("a.txt"), "edited\n").expect("edit");
        let target = shadow.snapshot("s", "turn 1 start").expect("snapshot");
        let outside = tempfile::tempdir().expect("outside");
        std::fs::remove_dir_all(fixture.workspace.join("link")).expect("remove");
        link_directory(outside.path(), fixture.workspace.join("link").as_std_path());
        std::fs::write(fixture.workspace.join("a.txt"), "later\n").expect("edit");
        let current = shadow.snapshot("s", "turn 1 end").expect("snapshot");

        let error = shadow
            .restore(&current.tree, &target.tree)
            .expect_err("refused");
        assert_eq!(
            error.message(),
            "checkpoint path link/file.txt is not safe to restore"
        );
        assert!(!outside.path().join("file.txt").exists());
        assert_eq!(
            std::fs::read_to_string(fixture.workspace.join("a.txt")).expect("read"),
            "later\n",
            "nothing is written when one path is refused"
        );
    }

    /// Makes `link` lead to `target`: a symbolic link, or on Windows a
    /// junction, which needs no privilege.
    fn link_directory(target: &std::path::Path, link: &std::path::Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).expect("link");
        #[cfg(windows)]
        {
            let made = std::process::Command::new("cmd.exe")
                .arg("/C")
                .arg("mklink")
                .arg("/J")
                .arg(link)
                .arg(target)
                .output()
                .expect("mklink");
            assert!(made.status.success(), "{made:?}");
        }
    }

    #[test]
    fn git_directory_names_follow_the_platform() {
        for windows in [false, true] {
            assert!(names_git_directory_on(".git", windows));
            assert!(names_git_directory_on(".GIT", windows));
            assert!(!names_git_directory_on(".gitignore", windows));
            assert!(!names_git_directory_on("git", windows));
            for name in [
                ".git.",
                ".git ",
                ".git. .",
                "GIT~1",
                "git~1",
                ".git::$INDEX_ALLOCATION",
            ] {
                assert_eq!(names_git_directory_on(name, windows), windows, "{name}");
            }
        }
    }

    #[test]
    fn a_shadow_of_another_workspace_is_refused() {
        if !git_present() {
            return;
        }
        let fixture = fixture();
        let shadow = open(&fixture);
        paths::write_private(&shadow.git_dir.join(WORKSPACE_FILE), "/elsewhere\n").expect("marker");
        let error = Shadow::open(&fixture.paths, &fixture.workspace).expect_err("refused");
        assert!(
            error.to_string().contains("belongs to /elsewhere"),
            "{error}"
        );
    }
}

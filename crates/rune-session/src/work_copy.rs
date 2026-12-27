//! A private working copy of a project, for an agent that changes files beside
//! others.
//!
//! The copy holds the project as it is now, uncommitted and untracked files
//! included, byte for byte: it is made by copying the files git lists, not by
//! checking them out, so line endings and filtered files stay as the user has
//! them. Its `.git` is a repository of its own that borrows the project's
//! objects. Git therefore works in the copy, and nothing done with it there, a
//! commit or a stash included, reaches the project's repository. In the project
//! only commands that read run.
//!
//! What was copied is recorded, so the changes made in the copy can be told
//! later, and brought back only to files that are still as they were.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::{self, Paths};
use rune_core::private_files::{self, Below, PrivateFiles};
use rune_core::{SortedMap, SortedSet};
use sha2::{Digest as _, Sha256};

use crate::shadow::{
    ChangeKind, GitFailure, GitResult, for_git, names_git_directory, run_git_named, trimmed,
};

/// Folder under the data root that holds one folder per copy.
const COPIES_DIR: &str = "copies";
/// The copied files, in a copy's folder.
const FILES: &str = "files";
/// What the files were when they were copied.
const BASE: &str = "base";
/// Held for as long as the process that made the copy lives.
const LOCK: &str = "lock";
/// Says that a copy holds work which is not in the project.
const KEPT: &str = "kept";
/// The project's files as they were before changes were brought back.
const OLD: &str = "old";
/// Where [`WorkCopy::catch_up`] puts the project's version of a file that both
/// sides changed, relative to the workspace. Git lists nothing in there.
pub const PROJECT_VERSIONS: &str = ".git/rune-project";
/// Most files, and most bytes, one copy is made of.
const MAX_FILES: usize = 200_000;
const MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// How deep repositories inside repositories are followed.
const MAX_NESTED: usize = 8;
/// Most threads that copy or read files.
const MAX_THREADS: usize = 8;
/// Deadline of one git command.
const DEADLINE: Duration = Duration::from_secs(120);
/// Settings of a repository that decide how git reads its files.
const CARRIED_SETTINGS: &str = r"^(core\.(autocrlf|eol|safecrlf|ignorecase|filemode|symlinks|precomposeunicode|excludesfile)|user\.(name|email))$";

/// What a file was: enough to tell whether it is still the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    kind: Kind,
    digest: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    File,
    Program,
    Link,
}

/// One file that is not as it was copied, by its path in the repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    path: String,
    before: Option<Stamp>,
    after: Option<Stamp>,
}

impl Change {
    /// How the file differs.
    #[must_use]
    pub const fn kind(&self) -> ChangeKind {
        match (&self.before, &self.after) {
            (None, _) => ChangeKind::Added,
            (_, None) => ChangeKind::Deleted,
            _ => ChangeKind::Modified,
        }
    }
}

/// One change that is in the project now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Returned {
    /// The file, relative to the workspace.
    pub path: String,
    /// What was done to it.
    pub kind: ChangeKind,
    /// Where its earlier content can be read until the copy is discarded.
    pub old: Option<Utf8PathBuf>,
    /// Where its new content can be read until the copy is discarded.
    pub new: Option<Utf8PathBuf>,
}

/// What became of the changes made in a copy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Return {
    /// All of them are in the project.
    Done(Vec<Returned>),
    /// None of them is, for this reason, because of these files.
    Refused {
        /// Words that follow "nothing was brought back:".
        reason: &'static str,
        /// The files, relative to the workspace where they are inside it.
        files: Vec<String>,
    },
}

/// Where copies are made.
#[derive(Clone, Debug)]
pub struct Copies {
    folder: Utf8PathBuf,
    environment: SortedMap<String, String>,
}

/// A project repository as git describes it.
struct Source {
    root: Utf8PathBuf,
    /// The workspace inside it, empty when they are the same.
    prefix: String,
    format: String,
    /// The object folder and the files git reads beside it, when they exist.
    objects: Utf8PathBuf,
    shallow: Utf8PathBuf,
    exclude: Utf8PathBuf,
    attributes: Utf8PathBuf,
}

/// One private copy. Its folder stays until [`WorkCopy::discard`] is called, so
/// work in it survives whatever ends the process.
#[derive(Debug)]
pub struct WorkCopy {
    copies: Copies,
    id: String,
    folder: Utf8PathBuf,
    files: Utf8PathBuf,
    root: Utf8PathBuf,
    prefix: String,
    /// The commit its history began at.
    head: String,
    base: SortedMap<String, Stamp>,
    objects: Vec<Utf8PathBuf>,
    left_out: Vec<String>,
    /// The user's private files in the project, which are never copied.
    private: Below,
    _lock: std::fs::File,
}

impl Copies {
    /// Copies are kept in the data folder, away from credentials and sessions.
    #[must_use]
    pub fn new(paths: &Paths) -> Self {
        Self {
            folder: paths.data_root.join(COPIES_DIR),
            environment: user_environment(),
        }
    }

    /// Runs git with exactly this environment instead of the user's.
    #[must_use]
    pub fn with_environment(mut self, environment: SortedMap<String, String>) -> Self {
        self.environment = environment;
        self
    }

    /// Copies the project `workspace` is in. `note` says for whom, for a person
    /// who finds the folder; `check` is asked now and then whether to go on.
    /// `place` is the [`WorkCopy::place`] of a discarded copy to use again.
    ///
    /// Copies an earlier process left without work in them are removed first.
    pub fn make(
        &self,
        workspace: &Utf8Path,
        note: &str,
        place: Option<&str>,
        check: &(dyn Fn() -> Result<()> + Sync),
    ) -> Result<WorkCopy> {
        let _ = self.clean_up();
        if let Some(place) = place {
            return self.make_as(place, workspace, note, check);
        }
        let id: String = rune_core::id::SessionId::generate()
            .as_str()
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .rev()
            .take(8)
            .collect();
        self.make_as(&id, workspace, note, check)
    }

    fn make_as(
        &self,
        id: &str,
        workspace: &Utf8Path,
        note: &str,
        check: &(dyn Fn() -> Result<()> + Sync),
    ) -> Result<WorkCopy> {
        let workspace = for_git(rune_policy::trust::canonical_workspace(workspace));
        let source = self.source(&workspace)?;
        let head = self.head(&source.root)?.ok_or_else(|| {
            needs_git("this repository has no commit yet").with_hint("commit the files once first")
        })?;
        // Asked before anything is written, so nothing ever lands in the project.
        let place = self
            .folder
            .ancestors()
            .find_map(|folder| folder.canonicalize_utf8().ok());
        if place.is_some_and(|place| for_git(place).starts_with(&source.root)) {
            return Err(needs_git(&format!(
                "Rune's data folder is inside the repository `{}`",
                source.root
            )));
        }
        let (folder, lock) = self.claim(id)?;
        let files = for_git(folder.join(FILES).canonicalize_utf8()?);
        private_files::copy_made(&inside(&files, &source.prefix), &workspace);
        let mut copy = WorkCopy {
            copies: self.clone(),
            id: id.to_owned(),
            folder,
            files,
            root: source.root.clone(),
            prefix: source.prefix.clone(),
            head: head.clone(),
            base: SortedMap::new(),
            objects: Vec::new(),
            left_out: Vec::new(),
            private: PrivateFiles::current().below(&workspace, &source.root),
            _lock: lock,
        };
        let filled = copy.fill(&source, &head, note, check);
        match filled {
            Ok(()) => Ok(copy),
            Err(error) => {
                let _ = copy.discard();
                Err(error)
            }
        }
    }

    /// Takes a folder of its own for a copy and holds its lock.
    ///
    /// Everyone who makes or removes copies passes through one lock first, so a
    /// folder is never seen between its creation and the taking of its lock.
    fn claim(&self, id: &str) -> Result<(Utf8PathBuf, std::fs::File)> {
        paths::create_dir_private(&self.folder)?;
        let _all = paths::lock_private(&self.folder.join(LOCK))?;
        let folder = self.folder.join(id);
        paths::create_dir_private(&folder)?;
        let lock = paths::lock_private(&folder.join(LOCK))?;
        std::fs::create_dir(folder.join(FILES))?;
        Ok((folder, lock))
    }

    /// Removes the copies whose process is gone, unless they hold work that is
    /// not in the project: those are marked and left alone.
    pub fn clean_up(&self) -> Result<()> {
        if !self.folder.is_dir() {
            return Ok(());
        }
        let mut abandoned = Vec::new();
        {
            let _all = paths::lock_private(&self.folder.join(LOCK))?;
            for entry in self.folder.read_dir_utf8()? {
                let folder = entry?.path().to_owned();
                if !folder.is_dir() || folder.join(KEPT).exists() {
                    continue;
                }
                let mut options = std::fs::OpenOptions::new();
                options.read(true).write(true);
                match options.open(folder.join(LOCK)) {
                    // The process that made it still works in it.
                    Ok(lock) if lock.try_lock().is_err() => {}
                    Ok(lock) => abandoned.push((folder, Some(lock))),
                    // Ended before it took its lock, or half removed.
                    Err(_) => abandoned.push((folder, None)),
                }
            }
        }
        for (folder, lock) in abandoned {
            if self.holds_work(&folder) {
                paths::write_private(&folder.join(KEPT), "")?;
                continue;
            }
            drop(lock);
            remove_folder(&folder)?;
        }
        Ok(())
    }

    /// The copies that hold work which is not in the project, of every project,
    /// each as the folder with its files. Changes nothing.
    pub fn kept(&self) -> Vec<Utf8PathBuf> {
        let mut kept: Vec<Utf8PathBuf> = self
            .folder
            .read_dir_utf8()
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path().to_owned())
            .filter(|folder| {
                folder.join(KEPT).exists()
                    || std::fs::File::open(folder.join(LOCK))
                        .is_ok_and(|lock| lock.try_lock_shared().is_ok() && self.holds_work(folder))
            })
            .map(|folder| folder.join(FILES))
            .collect();
        kept.sort_unstable();
        kept
    }

    /// Whether a left copy differs from what was copied. One that cannot be
    /// compared may, so it counts as different.
    fn holds_work(&self, folder: &Utf8Path) -> bool {
        // Written last: without it the copy was never finished or used.
        let Ok(base) = std::fs::read(folder.join(BASE)) else {
            return false;
        };
        let Some(base) = decode(&base) else {
            return true;
        };
        self.compare(&folder.join(FILES), &base)
            .map_or(true, |changes| !changes.is_empty())
    }

    /// Runs git in `cwd` without letting it write there.
    fn git(&self, cwd: &Utf8Path, args: &[&str]) -> GitResult {
        let mut argv: Vec<String> = [
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=.git/no-hooks",
            "-c",
            "core.quotepath=false",
            "-c",
            "core.longpaths=true",
        ]
        .map(str::to_owned)
        .into();
        argv.extend(args.iter().map(|arg| (*arg).to_owned()));
        run_git_named(
            &argv,
            args.first().copied().unwrap_or("git"),
            cwd,
            &self.environment,
            DEADLINE,
            None,
        )
    }

    fn source(&self, directory: &Utf8Path) -> Result<Source> {
        let args = [
            "rev-parse",
            "--show-toplevel",
            "--show-prefix",
            "--show-object-format",
            "--git-path",
            "objects",
            "--git-path",
            "shallow",
            "--git-path",
            "info/exclude",
            "--git-path",
            "info/attributes",
        ];
        let output = self.git(directory, &args).map_err(|failure| {
            needs_git(failure.error.message()).with_hint(
                "run `git init` in the project, commit the files once, then try again; \
                 without that a child can only read",
            )
        })?;
        let output = String::from_utf8_lossy(&output).replace('\r', "");
        let mut lines = output.lines();
        let mut next = || lines.next().unwrap_or_default().to_owned();
        let root = Utf8PathBuf::from(next());
        let prefix = next().trim_end_matches('/').to_owned();
        let format = next();
        // Relative to where git ran.
        let mut path = || directory.join(next());
        Ok(Source {
            root: for_git(root.canonicalize_utf8()?),
            prefix,
            format,
            objects: path(),
            shallow: path(),
            exclude: path(),
            attributes: path(),
        })
    }

    /// The commit a repository is at, when it has one.
    fn head(&self, root: &Utf8Path) -> Result<Option<String>> {
        match self.git(root, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]) {
            Ok(output) => Ok(Some(trimmed(&output))),
            Err(GitFailure { exit: Some(1), .. }) => Ok(None),
            Err(failure) => Err(failure.error),
        }
    }

    /// The files of a repository and of those inside it that git tracks or
    /// would, relative to `root`, and the inner repositories themselves.
    fn list(&self, root: &Utf8Path) -> Result<(SortedSet<String>, Vec<String>, Vec<String>)> {
        // Sorted once, when all are there.
        let mut files = Vec::new();
        let mut inner = Vec::new();
        let mut left_out = Vec::new();
        let mut pending = vec![(String::new(), 0_usize)];
        while let Some((within, depth)) = pending.pop() {
            let listed = self.git(
                &root.join(&within),
                &[
                    "ls-files",
                    "-z",
                    "--cached",
                    "--others",
                    "--exclude-standard",
                ],
            )?;
            for name in listed.split(|byte| *byte == 0) {
                if name.is_empty() {
                    continue;
                }
                let Ok(name) = std::str::from_utf8(name) else {
                    left_out.push(String::from_utf8_lossy(name).into_owned());
                    continue;
                };
                let path = join(&within, name.trim_end_matches('/'));
                let Ok(meta) = std::fs::symlink_metadata(root.join(&path)) else {
                    // Deleted, and not yet committed as deleted.
                    continue;
                };
                if !meta.is_dir() {
                    if meta.is_file() || meta.is_symlink() {
                        files.push(path);
                    } else {
                        left_out.push(path);
                    }
                    continue;
                }
                // A submodule, or a repository someone cloned into this one.
                if root.join(&path).join(".git").exists() && !inner.contains(&path) {
                    if depth >= MAX_NESTED {
                        left_out.push(path);
                        continue;
                    }
                    inner.push(path.clone());
                    pending.push((path, depth.saturating_add(1)));
                }
            }
            if files.len() > MAX_FILES {
                return Err(too_large(&format!("{MAX_FILES} files")));
            }
        }
        Ok((files.into_iter().collect(), inner, left_out))
    }

    /// How the files under `root` differ from `base`.
    fn compare(&self, root: &Utf8Path, base: &SortedMap<String, Stamp>) -> Result<Vec<Change>> {
        let (names, _, _) = self.list(root)?;
        let names = names.into_iter().chain(base.keys().cloned());
        let names: SortedSet<String> = names.collect();
        let names: Vec<String> = names.into_iter().collect();
        let now = in_parallel(&names, |name| stamp(&root.join(name)))?;
        Ok(names
            .into_iter()
            .zip(now)
            .filter_map(|(path, after)| {
                let before = base.get(&path).copied();
                let made_again = before.is_none() && is_generated(root, &path);
                (before != after && !made_again).then_some(Change {
                    path,
                    before,
                    after,
                })
            })
            .collect())
    }

    /// Makes `to` a repository of its own at the commit `source` is at, with
    /// the objects of `source` read from where they are.
    fn borrow_repository(&self, source: &Source, head: Option<&str>, to: &Utf8Path) -> Result<()> {
        let format = format!("--object-format={}", source.format);
        self.git(
            to,
            &[
                "-c",
                "init.defaultRefFormat=files",
                "init",
                "--quiet",
                "--template=",
                &format,
            ],
        )?;
        let git = to.join(".git");
        let info = git.join("objects").join("info");
        std::fs::create_dir_all(&info)?;
        std::fs::create_dir_all(git.join("info"))?;
        let objects = source.objects.as_str().replace('\\', "/");
        std::fs::write(info.join("alternates"), format!("{objects}\n"))?;
        for (from, name) in [
            (&source.shallow, "shallow"),
            (&source.exclude, "info/exclude"),
            (&source.attributes, "info/attributes"),
        ] {
            if from.is_file() {
                std::fs::copy(from, git.join(name))?;
            }
        }
        let mut settings = String::from("[core]\n\tlongpaths = true\n");
        // None of them set ends with status 1.
        let set = self
            .git(
                &source.root,
                &["config", "--local", "-z", "--get-regexp", CARRIED_SETTINGS],
            )
            .unwrap_or_default();
        for setting in String::from_utf8_lossy(&set).split('\0') {
            if let Some((name, value)) = setting.split_once('\n')
                && let Some((section, key)) = name.split_once('.')
            {
                let value = value.replace('\\', "\\\\").replace('"', "\\\"");
                let _ = writeln!(settings, "[{section}]\n\t{key} = \"{value}\"");
            }
        }
        let mut config = std::fs::read_to_string(git.join("config"))?;
        config.push_str(&settings);
        std::fs::write(git.join("config"), config)?;
        let Some(head) = head else {
            return Ok(());
        };
        let branch = self
            .git(&source.root, &["symbolic-ref", "--quiet", "HEAD"])
            .map(|name| trimmed(&name))
            .ok()
            .filter(|name| name.starts_with("refs/heads/"));
        let on_branch = branch.is_some_and(|branch| {
            let reference = git.join(&branch);
            reference
                .parent()
                .is_some_and(|parent| std::fs::create_dir_all(parent).is_ok())
                && std::fs::write(&reference, format!("{head}\n")).is_ok()
                && std::fs::write(git.join("HEAD"), format!("ref: {branch}\n")).is_ok()
        });
        if !on_branch {
            std::fs::write(git.join("HEAD"), format!("{head}\n"))?;
        }
        self.git(to, &["read-tree", "HEAD"])?;
        // Ends with status 1 when a file differs, which is what it is asked.
        let _ = self.git(to, &["update-index", "-q", "--refresh"]);
        Ok(())
    }
}

impl Drop for WorkCopy {
    fn drop(&mut self) {
        private_files::copy_gone(&self.workspace());
    }
}

impl WorkCopy {
    fn fill(
        &mut self,
        source: &Source,
        head: &str,
        note: &str,
        check: &(dyn Fn() -> Result<()> + Sync),
    ) -> Result<()> {
        paths::write_private(
            &self.folder.join("about.txt"),
            &format!(
                "A working copy of {} that Rune made for {note}.\nThe files are in `{FILES}`. \
                 Rune removes this folder once its changes are in the project.\n",
                source.root
            ),
        )?;
        let (names, inner, left_out) = self.copies.list(&source.root)?;
        let names: Vec<String> = names
            .into_iter()
            .filter(|name| !self.private.holds(&source.root.join(name)))
            .collect();
        let mut bytes = 0_u64;
        for name in &names {
            let meta = std::fs::symlink_metadata(source.root.join(name));
            bytes = bytes.saturating_add(meta.map_or(0, |meta| meta.len()));
        }
        let folders = names.iter().filter_map(|name| Utf8Path::new(name).parent());
        let folders: SortedSet<&str> = folders.map(Utf8Path::as_str).collect();
        if bytes > MAX_BYTES {
            return Err(too_large("2 GiB"));
        }
        let workspace = Utf8Path::new(&source.prefix);
        if !names
            .iter()
            .any(|name| Utf8Path::new(name).starts_with(workspace))
        {
            return Err(needs_git(&format!(
                "git ignores everything in the workspace, or it is empty; the repository is `{}`",
                source.root
            )));
        }
        for folder in folders {
            std::fs::create_dir_all(self.files.join(folder))?;
        }
        let stamps = in_parallel(&names, |name| {
            check()?;
            let to = self.files.join(name);
            match copy_entry(&source.root.join(name), &to) {
                // Deleted since it was listed.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(file_error(name, &error)),
                // Read from the copy, so it says what the copy holds.
                Ok(()) => stamp(&to),
            }
        })?;
        self.base = names
            .into_iter()
            .zip(stamps)
            .filter_map(|(name, stamp)| Some((name, stamp?)))
            .collect();
        self.left_out = left_out;
        self.copies
            .borrow_repository(source, Some(head), &self.files)?;
        self.objects.push(source.objects.clone());
        for name in inner {
            check()?;
            let to = self.files.join(&name);
            std::fs::create_dir_all(&to)?;
            let source = self.copies.source(&source.root.join(&name))?;
            let head = self.copies.head(&source.root)?;
            self.copies
                .borrow_repository(&source, head.as_deref(), &to)?;
            self.objects.push(source.objects);
        }
        paths::write_private_bytes(&self.folder.join(BASE), &encode(&self.base))
    }

    /// The folder in the copy that stands for the workspace.
    #[must_use]
    pub fn workspace(&self) -> Utf8PathBuf {
        inside(&self.files, &self.prefix)
    }

    /// Folders outside the copy that git reads the history from.
    #[must_use]
    pub fn objects(&self) -> &[Utf8PathBuf] {
        &self.objects
    }

    /// Files of the project that could not be copied, such as sockets.
    #[must_use]
    pub fn left_out(&self) -> &[String] {
        &self.left_out
    }

    /// The files changed in the copy since it was made, leaving out those git
    /// ignores.
    pub fn changes(&self) -> Result<Vec<Change>> {
        self.copies.compare(&self.files, &self.base)
    }

    /// Whether something was committed in the copy, on any branch. Commits do
    /// not come back.
    #[must_use]
    pub fn has_commits(&self) -> bool {
        let count = ["rev-list", "--count", "HEAD", "--branches", "--not"];
        self.copies
            .git(&self.files, &[&count[..], &[self.head.as_str()]].concat())
            .is_ok_and(|output| trimmed(&output) != "0")
    }

    /// A changed file as the workspace names it, or as the repository does when
    /// it lies outside the workspace.
    #[must_use]
    pub fn name(&self, change: &Change) -> String {
        self.inside(&change.path).unwrap_or(&change.path).to_owned()
    }

    fn inside<'a>(&self, path: &'a str) -> Option<&'a str> {
        if self.prefix.is_empty() {
            return Some(path);
        }
        path.strip_prefix(self.prefix.as_str())?.strip_prefix('/')
    }

    /// Names where the copy is, to make a later one there.
    #[must_use]
    pub fn place(&self) -> &str {
        &self.id
    }

    /// Takes over what changed in the project since the copy was made, so work
    /// that could not be brought back can be finished in it.
    ///
    /// A file changed on both sides stays as it is in the copy. Its project
    /// version is put into [`PROJECT_VERSIONS`] unless `hides` it, and it counts
    /// as seen from then on. Returns those files.
    pub fn catch_up(&mut self, hides: &dyn Fn(&str) -> bool) -> Result<Vec<String>> {
        let theirs = self.copies.compare(&self.root, &self.base)?;
        let versions = self.workspace().join(PROJECT_VERSIONS);
        let _ = std::fs::remove_dir_all(&versions);
        let mut both = Vec::new();
        for change in theirs {
            if self.private.holds(&self.root.join(&change.path)) {
                continue;
            }
            let (from, to) = (self.root.join(&change.path), self.files.join(&change.path));
            let place = |to: &Utf8Path| -> std::io::Result<()> {
                if let Some(folder) = to.parent() {
                    std::fs::create_dir_all(folder)?;
                }
                copy_entry(&from, to)
            };
            let ours = stamp(&to)?;
            if ours == change.before {
                if change.before.is_some() {
                    let _ = std::fs::remove_file(&to);
                }
                if change.after.is_some() {
                    place(&to).map_err(|error| file_error(&change.path, &error))?;
                }
            } else if ours != change.after {
                let name = self.name(&change);
                if change.after.is_some() && !hides(&name) {
                    place(&versions.join(&name)).map_err(|error| file_error(&name, &error))?;
                }
                both.push(name);
            }
            match change.after {
                Some(stamp) => self.base.insert(change.path, stamp),
                None => self.base.remove(&change.path),
            };
        }
        paths::write_private_bytes(&self.folder.join(BASE), &encode(&self.base))?;
        Ok(both)
    }

    /// Notes that the copy holds work which stays out of the project, so it is
    /// never cleaned up. Returns the folder with the files.
    pub fn keep(&self) -> Utf8PathBuf {
        let _ = paths::write_private(&self.folder.join(KEPT), "");
        self.workspace()
    }

    /// Removes the copy and all that is in it.
    pub fn discard(self) -> Result<()> {
        let folder = self.folder.clone();
        // Tells a later clean up that nothing in here is missed, should this
        // removal be cut short.
        let _ = std::fs::remove_file(folder.join(BASE));
        let _ = std::fs::remove_file(folder.join(KEPT));
        // Lets go of the lock.
        drop(self);
        remove_folder(&folder)
    }

    /// Puts all of `changes` into the project, or none.
    ///
    /// Nothing is written when a file is not as it was copied, or `refuses` one.
    /// `secure` is told which existing files are about to change, before any
    /// does. New content is staged beside its place first and then moved there,
    /// so no file is ever half written, and a failure on the way puts back what
    /// was already moved.
    pub fn bring_back(
        &self,
        changes: &[Change],
        refuses: &mut dyn FnMut(&str) -> bool,
        secure: &mut dyn FnMut(&[String]),
    ) -> Result<Return> {
        let named = |files: Vec<&Change>, reason: &'static str| {
            Ok(Return::Refused {
                reason,
                files: files.into_iter().map(|change| self.name(change)).collect(),
            })
        };
        let outside: Vec<&Change> = changes
            .iter()
            .filter(|change| self.inside(&change.path).is_none() || !is_plain(&change.path))
            .collect();
        if !outside.is_empty() {
            return named(outside, "it changed files outside the workspace");
        }
        let private: Vec<&Change> = changes
            .iter()
            .filter(|change| self.private.holds(&self.root.join(&change.path)))
            .collect();
        if !private.is_empty() {
            return named(private, "these are private files of the user");
        }
        let refused: Vec<&Change> = changes
            .iter()
            .filter(|change| refuses(&self.name(change)))
            .collect();
        if !refused.is_empty() {
            return named(refused, "a rule refuses these files");
        }
        let mut work = Vec::new();
        let mut conflicts = Vec::new();
        for change in changes {
            if self.blocked_above(change, changes) {
                conflicts.push(change);
                continue;
            }
            match stamp(&self.root.join(&change.path)) {
                Ok(now) if now == change.before => work.push(change),
                // The project came to the same content by itself.
                Ok(now) if now == change.after => {}
                _ => conflicts.push(change),
            }
        }
        if !conflicts.is_empty() {
            return named(conflicts, CONFLICT);
        }
        let existing: Vec<String> = work
            .iter()
            .filter(|change| change.before.is_some())
            .map(|change| self.name(change))
            .collect();
        secure(&existing);
        let old = self.folder.join(OLD);
        let _ = std::fs::remove_dir_all(&old);
        paths::create_dir_private(&old)?;
        let mut moving = Moving::new(self, &old);
        match moving.run(&work) {
            Ok(true) => Ok(Return::Done(
                work.iter()
                    .enumerate()
                    .map(|(index, change)| Returned {
                        path: self.name(change),
                        kind: change.kind(),
                        old: change.before.map(|_| old.join(index.to_string())),
                        new: change.after.map(|_| self.files.join(&change.path)),
                    })
                    .collect(),
            )),
            Ok(false) => {
                let at = moving.at.min(work.len().saturating_sub(1));
                moving.undo();
                named(work.get(at).copied().into_iter().collect(), CONFLICT)
            }
            Err(error) => {
                moving.undo();
                Err(error)
            }
        }
    }

    /// Whether something above a file in the project keeps it from being
    /// written there: a link, which could lead anywhere, or a file.
    fn blocked_above(&self, change: &Change, changes: &[Change]) -> bool {
        let mut path = Utf8PathBuf::new();
        let mut parents = Utf8Path::new(&change.path).components();
        parents.next_back();
        for part in parents {
            path.push(part.as_str());
            match std::fs::symlink_metadata(self.root.join(&path)) {
                Ok(meta) if meta.is_dir() && !meta.is_symlink() => {}
                Ok(_) => {
                    let name = path.as_str().replace('\\', "/");
                    let goes = changes
                        .iter()
                        .any(|other| other.path == name && other.after.is_none());
                    return !goes;
                }
                Err(_) => return false,
            }
        }
        false
    }
}

const CONFLICT: &str = "the project changed these files meanwhile";

/// Changes on their way into the project, and what takes them back out.
struct Moving<'a> {
    copy: &'a WorkCopy,
    old: &'a Utf8Path,
    /// The new content of each change, staged in the project.
    staged: Vec<Option<Utf8PathBuf>>,
    /// Folders made for new files, outermost first.
    made: Vec<Utf8PathBuf>,
    /// Changes already in place.
    done: Vec<&'a Change>,
    /// Where each of them was in the list, which names its old content.
    order: Vec<usize>,
    /// The change being worked on.
    at: usize,
}

impl<'a> Moving<'a> {
    fn new(copy: &'a WorkCopy, old: &'a Utf8Path) -> Self {
        Self {
            copy,
            old,
            staged: Vec::new(),
            made: Vec::new(),
            done: Vec::new(),
            order: Vec::new(),
            at: 0,
        }
    }

    /// Moves every change into place. False when a file changed at the last
    /// moment; [`Self::undo`] then takes back what was done.
    fn run(&mut self, work: &[&'a Change]) -> Result<bool> {
        let root = &self.copy.root;
        for (index, change) in work.iter().enumerate() {
            self.at = index;
            let target = root.join(&change.path);
            if change.before.is_some() {
                copy_entry(&target, &self.old.join(index.to_string()))
                    .map_err(|error| file_error(&change.path, &error))?;
            }
            if change.after.is_none() {
                self.staged.push(None);
                continue;
            }
            // The nearest folder that is there already, which is on the same
            // disk as the place the file goes to.
            let near = target
                .ancestors()
                .skip(1)
                .find(|folder| folder.is_dir())
                .unwrap_or(root);
            let staged = near.join(format!(".rune-{}-{index}", self.copy.id));
            self.staged.push(Some(staged.clone()));
            self.stage(change, &target, &staged)
                .map_err(|error| file_error(&change.path, &error))?;
        }
        // Deletions first, so a folder that becomes a file, or the other way
        // round, is out of the way.
        let deletions = work.iter().enumerate().filter(|(_, c)| c.after.is_none());
        let writes = work.iter().enumerate().filter(|(_, c)| c.after.is_some());
        for (index, change) in deletions.chain(writes) {
            self.at = index;
            let target = root.join(&change.path);
            if stamp(&target)? != change.before {
                return Ok(false);
            }
            let failed = |error: std::io::Error| file_error(&change.path, &error);
            if let Some(Some(staged)) = self.staged.get(index).cloned() {
                self.make_folders(&target).map_err(failed)?;
                replace(&staged, &target).map_err(failed)?;
                if let Some(slot) = self.staged.get_mut(index) {
                    *slot = None;
                }
            } else {
                std::fs::remove_file(&target).map_err(failed)?;
                self.remove_empty(&change.path);
            }
            self.done.push(change);
            self.order.push(index);
        }
        Ok(true)
    }

    /// Writes the new content where a rename can put it in place at once.
    fn stage(&self, change: &Change, target: &Utf8Path, staged: &Utf8Path) -> std::io::Result<()> {
        copy_entry(&self.copy.files.join(&change.path), staged)?;
        if change.after.is_some_and(|after| after.kind == Kind::Link) {
            return Ok(());
        }
        #[cfg(unix)]
        if let (Ok(meta), Some(before), Some(after)) =
            (std::fs::metadata(target), change.before, change.after)
            && before.kind == after.kind
        {
            // The copy may have lost a mode the project's file has.
            std::fs::set_permissions(staged, meta.permissions())?;
        }
        #[cfg(not(unix))]
        let _ = target;
        let file = std::fs::OpenOptions::new().write(true).open(staged)?;
        // The file is new to the project now. A build that ran since the child
        // wrote it would otherwise take it for one it has seen.
        let _ = file.set_modified(std::time::SystemTime::now());
        file.sync_all()
    }

    fn make_folders(&mut self, target: &Utf8Path) -> std::io::Result<()> {
        let missing: Vec<Utf8PathBuf> = target
            .ancestors()
            .skip(1)
            .take_while(|folder| !folder.exists())
            .map(Utf8Path::to_owned)
            .collect();
        for folder in missing.into_iter().rev() {
            std::fs::create_dir(&folder)?;
            self.made.push(folder);
        }
        Ok(())
    }

    /// Removes the folders a deletion left empty that the copy has not either.
    fn remove_empty(&self, path: &str) {
        for parent in Utf8Path::new(path).ancestors().skip(1) {
            if parent.as_str().is_empty()
                || parent == Utf8Path::new(&self.copy.prefix)
                || self.copy.files.join(parent).is_dir()
                || std::fs::remove_dir(self.copy.root.join(parent)).is_err()
            {
                break;
            }
        }
    }

    /// Puts the project back as it was before [`Self::run`].
    fn undo(&mut self) {
        for (change, index) in self.done.drain(..).zip(self.order.drain(..)).rev() {
            let target = self.copy.root.join(&change.path);
            if change.before.is_none() {
                let _ = std::fs::remove_file(&target);
                continue;
            }
            if let Some(parent) = target.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let staged = target.with_file_name(format!(".rune-{}-old", self.copy.id));
            if copy_entry(&self.old.join(index.to_string()), &staged).is_ok() {
                let _ = replace(&staged, &target);
            }
        }
        for staged in self.staged.drain(..).flatten() {
            let _ = std::fs::remove_file(staged);
        }
        for folder in self.made.drain(..).rev() {
            let _ = std::fs::remove_dir(folder);
        }
    }
}

/// Moves a staged file over its target. Another program that has the file open
/// for a moment, as a virus scanner does, is waited for.
fn replace(staged: &Utf8Path, target: &Utf8Path) -> std::io::Result<()> {
    let mut tries = 0_u8;
    loop {
        match std::fs::rename(staged, target) {
            Err(error)
                if cfg!(windows)
                    && error.kind() == std::io::ErrorKind::PermissionDenied
                    && tries < 20 =>
            {
                tries = tries.saturating_add(1);
                std::thread::sleep(Duration::from_millis(25));
            }
            done => return done,
        }
    }
}

/// Copies a file with its mode, or a link as a link.
fn copy_entry(from: &Utf8Path, to: &Utf8Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(from)?;
    if !meta.is_symlink() {
        return std::fs::copy(from, to).map(drop);
    }
    let target = std::fs::read_link(from)?;
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, to)
    }
    #[cfg(windows)]
    {
        if std::fs::metadata(from).is_ok_and(|meta| meta.is_dir()) {
            std::os::windows::fs::symlink_dir(target, to)
        } else {
            std::os::windows::fs::symlink_file(target, to)
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
}

/// What is at a path: none when nothing is, or a folder.
fn stamp(path: &Utf8Path) -> Result<Option<Stamp>> {
    let failed = |error: &std::io::Error| file_error(path.as_str(), error);
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(failed(&error)),
    };
    let mut hasher = Sha256::new();
    let kind = if meta.is_symlink() {
        let target = std::fs::read_link(path).map_err(|error| failed(&error))?;
        hasher.update(target.to_string_lossy().as_bytes());
        Kind::Link
    } else if meta.is_file() {
        let mut file = std::fs::File::open(path).map_err(|error| failed(&error))?;
        std::io::copy(&mut file, &mut hasher).map_err(|error| failed(&error))?;
        if is_program(&meta) {
            Kind::Program
        } else {
            Kind::File
        }
    } else {
        return Ok(None);
    };
    Ok(Some(Stamp {
        kind,
        digest: hasher.finalize().into(),
    }))
}

#[cfg(unix)]
fn is_program(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_program(_meta: &std::fs::Metadata) -> bool {
    false
}

/// Runs `work` for every name on a few threads and returns what each gave, in
/// order. The first failure ends it.
fn in_parallel<T: Send>(
    names: &[String],
    work: impl Fn(&str) -> Result<T> + Sync,
) -> Result<Vec<T>> {
    let threads = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(MAX_THREADS)
        .min(names.len());
    let next = AtomicUsize::new(0);
    let failure: Mutex<Option<RuneError>> = Mutex::new(None);
    let parts: Vec<Vec<(usize, T)>> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(name) = names.get(index) else {
                            return done;
                        };
                        match work(name) {
                            Ok(value) => done.push((index, value)),
                            Err(error) => {
                                next.store(names.len(), Ordering::Relaxed);
                                failure
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .get_or_insert(error);
                                return done;
                            }
                        }
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap_or_default())
            .collect()
    });
    if let Some(error) = failure.into_inner().unwrap_or_else(PoisonError::into_inner) {
        return Err(error);
    }
    let mut all: Vec<(usize, T)> = parts.into_iter().flatten().collect();
    rune_core::sort::by_key(&mut all, |(index, _)| *index);
    if all.len() < names.len() {
        return Err(RuneError::new(
            ErrorCode::Internal,
            "a thread that copies files ended early",
        ));
    }
    Ok(all.into_iter().map(|(_, value)| value).collect())
}

/// Removes a copy's folder. A program that still has a file in it open is given
/// a moment to let go.
fn remove_folder(folder: &Utf8Path) -> Result<()> {
    let mut tries = 0_u8;
    loop {
        match std::fs::remove_dir_all(folder) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) if tries < 20 => {
                tries = tries.saturating_add(1);
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(file_error(folder.as_str(), &error)),
        }
    }
}

/// `f`, `x` or `l`, the digest in hex, a space, the path and a zero byte.
fn encode(base: &SortedMap<String, Stamp>) -> Vec<u8> {
    let mut text = String::new();
    for (path, stamp) in base {
        text.push(match stamp.kind {
            Kind::File => 'f',
            Kind::Program => 'x',
            Kind::Link => 'l',
        });
        for byte in stamp.digest {
            let _ = write!(text, "{byte:02x}");
        }
        let _ = write!(text, " {path}\0");
    }
    text.into_bytes()
}

fn decode(bytes: &[u8]) -> Option<SortedMap<String, Stamp>> {
    let mut base = Vec::new();
    for record in std::str::from_utf8(bytes).ok()?.split_terminator('\0') {
        let (head, path) = record.split_once(' ')?;
        let (kind, hex) = head.split_at_checked(1)?;
        let kind = match kind {
            "f" => Kind::File,
            "x" => Kind::Program,
            "l" => Kind::Link,
            _ => return None,
        };
        let mut digest = [0_u8; 32];
        for (index, byte) in digest.iter_mut().enumerate() {
            let at = index.saturating_mul(2);
            *byte = u8::from_str_radix(hex.get(at..at.saturating_add(2))?, 16).ok()?;
        }
        base.push((path.to_owned(), Stamp { kind, digest }));
    }
    Some(base.into_iter().collect())
}

/// Whether a file lies in a folder of what a tool can make again, which a
/// repository without a `.gitignore` does not say: a cache, an environment or
/// installed packages. They do not count as changes elsewhere either.
fn is_generated(root: &Utf8Path, path: &str) -> bool {
    Utf8Path::new(path).ancestors().skip(1).any(|folder| {
        matches!(
            folder.file_name(),
            Some("__pycache__" | "node_modules" | ".pytest_cache")
        ) || (!folder.as_str().is_empty()
            && ["CACHEDIR.TAG", "pyvenv.cfg"]
                .iter()
                .any(|mark| root.join(folder).join(mark).exists()))
    })
}

/// Whether a path stays under the folder it is joined to and out of `.git`.
fn is_plain(path: &str) -> bool {
    !path.is_empty()
        && Utf8Path::new(path)
            .components()
            .all(|part| matches!(part, Utf8Component::Normal(name) if !names_git_directory(name)))
}

/// The folder `prefix` of `root`, which may be `root` itself.
fn inside(root: &Utf8Path, prefix: &str) -> Utf8PathBuf {
    if prefix.is_empty() {
        root.to_owned()
    } else {
        root.join(prefix)
    }
}

fn join(within: &str, name: &str) -> String {
    if within.is_empty() {
        name.to_owned()
    } else {
        format!("{within}/{name}")
    }
}

fn needs_git(why: &str) -> RuneError {
    RuneError::new(
        ErrorCode::InvalidState,
        format!("a child that changes files works in a copy made with git: {why}"),
    )
}

fn too_large(limit: &str) -> RuneError {
    RuneError::new(
        ErrorCode::TooLarge,
        format!("the project has more than {limit} that git does not ignore, too much to copy"),
    )
    .with_hint("ignore generated files and large data in `.gitignore`")
}

fn file_error(path: &str, error: &std::io::Error) -> RuneError {
    RuneError::new(ErrorCode::IoFailure, format!("`{path}`: {error}"))
}

/// What git gets of this process's environment: what it needs to start and to
/// find the user's own settings, which say what is ignored and whose folders
/// are trusted.
fn user_environment() -> SortedMap<String, String> {
    const INHERITED: &[&str] = &[
        "PATH",
        "SystemRoot",
        "TEMP",
        "TMP",
        "TMPDIR",
        "HOME",
        "USERPROFILE",
        "HOMEDRIVE",
        "HOMEPATH",
        "APPDATA",
        "LOCALAPPDATA",
        "ProgramData",
        "XDG_CONFIG_HOME",
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
        "GIT_CONFIG_NOSYSTEM",
    ];
    let inherited = INHERITED
        .iter()
        .filter_map(|name| Some(((*name).to_owned(), std::env::var(name).ok()?)));
    let mut environment: SortedMap<String, String> = inherited.into_iter().collect();
    for (name, value) in [
        ("GIT_OPTIONAL_LOCKS", "0"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("LC_ALL", "C"),
    ] {
        environment.insert(name.to_owned(), value.to_owned());
    }
    environment
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A throwaway repository with a home and a git configuration of its own.
    struct Fixture {
        _root: tempfile::TempDir,
        base: Utf8PathBuf,
        project: Utf8PathBuf,
        copies: Copies,
    }

    fn environment(base: &Utf8Path) -> SortedMap<String, String> {
        let mut environment = user_environment();
        for name in ["HOME", "USERPROFILE", "XDG_CONFIG_HOME"] {
            environment.insert(name.to_owned(), base.join("home").to_string());
        }
        environment.insert(
            "GIT_CONFIG_GLOBAL".to_owned(),
            base.join("home/gitconfig").to_string(),
        );
        environment.insert("GIT_CONFIG_NOSYSTEM".to_owned(), "1".to_owned());
        environment
    }

    fn fixture() -> Fixture {
        let root = tempfile::tempdir().expect("tempdir");
        let base = Utf8PathBuf::from_path_buf(root.path().canonicalize().expect("canonical"))
            .expect("utf8");
        let base = for_git(base);
        let project = base.join("work");
        std::fs::create_dir_all(base.join("home")).expect("home");
        std::fs::create_dir(&project).expect("project");
        std::fs::write(
            base.join("home/gitconfig"),
            "[user]\n\tname = t\n\temail = t@t\n[core]\n\texcludesFile = ~/ignored\n\
             [protocol \"file\"]\n\tallow = always\n",
        )
        .expect("config");
        std::fs::write(base.join("home/ignored"), "*.mine\n").expect("ignored");
        let paths = Paths {
            config_root: base.join("config"),
            state_root: base.join("state"),
            data_root: base.join("data"),
        };
        let copies = Copies::new(&paths).with_environment(environment(&base));
        let fixture = Fixture {
            _root: root,
            base,
            project,
            copies,
        };
        fixture.git(&["init", "-q", "-b", "topic/one"]);
        fixture
    }

    /// A repository with one commit and each kind of change on top of it.
    fn busy() -> Fixture {
        let fixture = fixture();
        fixture.write(".gitignore", "target/\n");
        for name in [
            "kept.txt",
            "edited.txt",
            "staged.txt",
            "gone.txt",
            "sub/deep.txt",
        ] {
            fixture.write(name, &format!("{name} one\n"));
        }
        fixture.git(&["add", "-A"]);
        fixture.git(&["commit", "-qm", "first"]);
        fixture.write("stashed.txt", "stashed\n");
        fixture.git(&["add", "-A"]);
        fixture.git(&["stash", "-q"]);
        fixture.write("edited.txt", "edited by the user\n");
        fixture.write("staged.txt", "staged by the user\n");
        fixture.git(&["add", "staged.txt"]);
        fixture.write("new/untracked.txt", "untracked\n");
        fixture.write("target/output.bin", "ignored\n");
        fixture.write("notes.mine", "ignored by the user's own rules\n");
        std::fs::remove_file(fixture.project.join("gone.txt")).expect("remove");
        fixture
    }

    impl Fixture {
        fn git_in(&self, cwd: &Utf8Path, args: &[&str]) -> String {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(cwd)
                .env_clear()
                .envs(environment(&self.base))
                .output()
                .expect("git runs");
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).into_owned()
        }

        fn git(&self, args: &[&str]) -> String {
            self.git_in(&self.project, args)
        }

        fn write(&self, name: &str, text: &str) {
            write(&self.project, name, text);
        }

        fn read(&self, name: &str) -> Option<String> {
            std::fs::read_to_string(self.project.join(name)).ok()
        }

        fn make(&self) -> WorkCopy {
            self.copies
                .make(&self.project, "a test", None, &|| Ok(()))
                .expect("copy")
        }

        fn folders(&self) -> usize {
            self.copies
                .folder
                .read_dir_utf8()
                .expect("copies")
                .filter(|entry| entry.as_ref().is_ok_and(|entry| entry.path().is_dir()))
                .count()
        }
    }

    fn write(root: &Utf8Path, name: &str, text: &str) {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
        std::fs::write(path, text).expect("write");
    }

    /// Every file under a folder with its bytes, `.git` included.
    fn snapshot(root: &Utf8Path) -> SortedMap<String, Vec<u8>> {
        let mut files = SortedMap::new();
        let mut pending = vec![root.to_owned()];
        while let Some(folder) = pending.pop() {
            for entry in folder.read_dir_utf8().expect("folder") {
                let path = entry.expect("entry").path().to_owned();
                if path.is_dir() {
                    files.insert(format!("{path}/"), Vec::new());
                    pending.push(path);
                } else {
                    files.insert(path.to_string(), std::fs::read(&path).expect("read"));
                }
            }
        }
        files
    }

    fn bring(copy: &WorkCopy) -> Return {
        let changes = copy.changes().expect("changes");
        copy.bring_back(&changes, &mut |_| false, &mut |_| {})
            .expect("brought back")
    }

    fn names(copy: &WorkCopy) -> Vec<(ChangeKind, String)> {
        copy.changes()
            .expect("changes")
            .iter()
            .map(|change| (change.kind(), copy.name(change)))
            .collect()
    }

    #[test]
    fn a_copy_holds_the_project_as_it_is_and_leaves_it_untouched() {
        let fixture = busy();
        let before = snapshot(&fixture.project);
        let copy = fixture.make();
        let read = |name: &str| std::fs::read_to_string(copy.workspace().join(name)).ok();
        assert_eq!(read("edited.txt").as_deref(), Some("edited by the user\n"));
        assert_eq!(read("staged.txt").as_deref(), Some("staged by the user\n"));
        assert_eq!(read("new/untracked.txt").as_deref(), Some("untracked\n"));
        assert_eq!(read("sub/deep.txt").as_deref(), Some("sub/deep.txt one\n"));
        for absent in ["gone.txt", "target/output.bin", "notes.mine", "stashed.txt"] {
            assert_eq!(read(absent), None, "{absent}");
        }
        assert!(names(&copy).is_empty(), "{:?}", names(&copy));

        // Git works there, on the same branch and history.
        let inside = copy.workspace();
        assert_eq!(
            fixture
                .git_in(&inside, &["branch", "--show-current"])
                .trim(),
            "topic/one"
        );
        assert!(
            fixture
                .git_in(&inside, &["log", "--oneline"])
                .contains("first")
        );
        assert!(
            fixture
                .git_in(&inside, &["diff", "--", "edited.txt"])
                .contains("+edited by the user")
        );
        // And nothing done with it there reaches the user's repository.
        write(&inside, "kept.txt", "changed by the child\n");
        fixture.git_in(&inside, &["stash", "-q"]);
        fixture.git_in(&inside, &["stash", "pop", "-q"]);
        fixture.git_in(&inside, &["add", "-A"]);
        fixture.git_in(&inside, &["commit", "-qm", "by the child"]);
        fixture.git_in(&inside, &["checkout", "-q", "-b", "other"]);
        assert_eq!(snapshot(&fixture.project), before);
        // A commit in the copy is still a change to bring back.
        assert_eq!(
            names(&copy),
            [(ChangeKind::Modified, "kept.txt".to_owned())]
        );
        copy.discard().expect("discard");
        assert_eq!(fixture.folders(), 0);
        assert_eq!(snapshot(&fixture.project), before);
    }

    #[test]
    fn a_commit_in_a_copy_is_noticed_on_any_branch() {
        let fixture = busy();
        let copy = fixture.make();
        assert!(!copy.has_commits());
        let git = |args: &[&str]| {
            let who = ["-c", "user.name=t", "-c", "user.email=t@t"];
            fixture.git_in(&copy.workspace(), &[&who, args].concat())
        };
        let branch = git(&["branch", "--show-current"]);
        git(&["checkout", "-q", "-b", "other"]);
        assert!(!copy.has_commits());
        git(&["commit", "-q", "--allow-empty", "-m", "one"]);
        git(&["checkout", "-q", branch.trim()]);
        assert!(copy.has_commits());
    }

    #[test]
    fn a_copy_keeps_line_endings_whatever_git_would_store() {
        let fixture = fixture();
        fixture.write(".gitattributes", "* text=auto eol=lf\n");
        fixture.write("windows.txt", "one\r\ntwo\r\n");
        fixture.git(&["add", "-A"]);
        fixture.git(&["commit", "-qm", "first"]);
        fixture.write("mixed.txt", "one\r\ntwo\n");
        let copy = fixture.make();
        let read = |name: &str| std::fs::read(copy.workspace().join(name)).expect("read");
        assert_eq!(read("windows.txt"), b"one\r\ntwo\r\n");
        assert_eq!(read("mixed.txt"), b"one\r\ntwo\n");
        write(&copy.workspace(), "windows.txt", "one\r\n2\r\n");
        assert!(matches!(bring(&copy), Return::Done(done) if done.len() == 1));
        assert_eq!(fixture.read("windows.txt").as_deref(), Some("one\r\n2\r\n"));
        copy.discard().expect("discard");
    }

    #[test]
    fn a_project_without_a_commit_or_repository_is_refused_with_what_to_do() {
        let fixture = fixture();
        fixture.write("a.txt", "a\n");
        let refused = |at: &Utf8Path| {
            let error = fixture
                .copies
                .make(at, "a test", None, &|| Ok(()))
                .expect_err("refused");
            format!("{} {}", error.message(), error.hint().unwrap_or_default())
        };
        let text = refused(&fixture.project);
        assert!(text.contains("no commit yet"), "{text}");
        assert!(text.contains("commit the files once first"), "{text}");
        let plain = fixture.base.join("plain");
        std::fs::create_dir(&plain).expect("folder");
        let text = refused(&plain);
        assert!(text.contains("not a git repository"), "{text}");
        assert!(text.contains("git init"), "{text}");
        assert!(!fixture.copies.folder.exists() || fixture.folders() == 0);
    }

    #[test]
    fn a_data_folder_inside_the_project_is_refused_before_anything_is_written() {
        let fixture = busy();
        let before = snapshot(&fixture.project);
        let copies = Copies {
            folder: fixture.project.join("rune/data/copies"),
            environment: environment(&fixture.base),
        };
        let error = copies
            .make(&fixture.project, "a test", None, &|| Ok(()))
            .expect_err("refused");
        assert!(error.message().contains("inside the repository"), "{error}");
        assert_eq!(snapshot(&fixture.project), before);
    }

    #[test]
    fn a_subfolder_workspace_works_in_the_same_subfolder_and_only_there() {
        let fixture = busy();
        let workspace = fixture.project.join("sub");
        let copy = fixture
            .copies
            .make(&workspace, "a test", None, &|| Ok(()))
            .expect("copy");
        assert!(copy.workspace().ends_with("sub"));
        assert!(copy.workspace().join("../kept.txt").exists());
        write(&copy.workspace(), "deep.txt", "child\n");
        assert_eq!(
            names(&copy),
            [(ChangeKind::Modified, "deep.txt".to_owned())]
        );
        write(&copy.workspace(), "../kept.txt", "child\n");
        assert_eq!(
            bring(&copy),
            Return::Refused {
                reason: "it changed files outside the workspace",
                files: vec!["kept.txt".to_owned()],
            }
        );
        assert_eq!(
            fixture.read("sub/deep.txt").as_deref(),
            Some("sub/deep.txt one\n")
        );
        copy.discard().expect("discard");
    }

    #[test]
    fn a_linked_worktree_and_a_submodule_are_copied_with_their_history() {
        let fixture = busy();
        let library = fixture.base.join("library");
        std::fs::create_dir(&library).expect("folder");
        fixture.git_in(&library, &["init", "-q"]);
        write(&library, "lib.txt", "library\n");
        fixture.git_in(&library, &["add", "-A"]);
        fixture.git_in(&library, &["commit", "-qm", "library"]);
        let linked = fixture.base.join("linked");
        fixture.git(&["worktree", "add", "-q", "-b", "two", linked.as_str()]);
        fixture.git_in(
            &linked,
            &["submodule", "add", "-q", library.as_str(), "vendor/lib"],
        );
        fixture.git_in(&linked, &["commit", "-qm", "with the library"]);
        write(&linked, "vendor/lib/lib.txt", "library, edited\n");
        let before = snapshot(&fixture.base.join("work"));
        let copy = fixture
            .copies
            .make(&linked, "a test", None, &|| Ok(()))
            .expect("copy");
        let inside = copy.workspace();
        assert_eq!(
            fixture
                .git_in(&inside, &["branch", "--show-current"])
                .trim(),
            "two"
        );
        assert_eq!(
            std::fs::read_to_string(inside.join("vendor/lib/lib.txt")).expect("read"),
            "library, edited\n"
        );
        assert!(
            fixture
                .git_in(&inside.join("vendor/lib"), &["log", "--oneline"])
                .contains("library")
        );
        write(&inside, "vendor/lib/more.txt", "new in the submodule\n");
        assert_eq!(
            names(&copy),
            [(ChangeKind::Added, "vendor/lib/more.txt".to_owned())]
        );
        assert_eq!(snapshot(&fixture.base.join("work")), before);
        copy.discard().expect("discard");
    }

    #[test]
    fn changes_come_back_together_and_leave_nothing_else_behind() {
        let fixture = busy();
        let copy = fixture.make();
        let inside = copy.workspace();
        write(&inside, "edited.txt", "edited by both\n");
        write(&inside, "made/by/child.txt", "new\n");
        write(&inside, "target/built.bin", "ignored\n");
        std::fs::remove_file(inside.join("kept.txt")).expect("remove");
        // What tools make again is no change, ignored or not.
        write(&inside, "lib/__pycache__/a.pyc", "made again");
        write(&inside, "venv/pyvenv.cfg", "home = x");
        write(&inside, "venv/bin/tool", "made again");
        // A folder that becomes a file.
        std::fs::remove_dir_all(inside.join("sub")).expect("remove");
        write(&inside, "sub", "a file now\n");
        let index = std::fs::read(fixture.project.join(".git/index")).expect("index");
        let changes = copy.changes().expect("changes");
        let mut secured = Vec::new();
        let done = copy
            .bring_back(&changes, &mut |_| false, &mut |files| {
                assert_eq!(fixture.read("kept.txt").as_deref(), Some("kept.txt one\n"));
                secured = files.to_vec();
            })
            .expect("brought back");
        assert_eq!(secured, ["edited.txt", "kept.txt", "sub/deep.txt"]);
        let Return::Done(done) = done else {
            panic!("{done:?}");
        };
        assert_eq!(done.len(), 5);
        let edited = done
            .iter()
            .find(|one| one.path == "edited.txt")
            .expect("edited");
        assert_eq!(
            std::fs::read_to_string(edited.old.as_ref().expect("old")).expect("read"),
            "edited by the user\n"
        );
        assert_eq!(
            fixture.read("edited.txt").as_deref(),
            Some("edited by both\n")
        );
        assert_eq!(fixture.read("made/by/child.txt").as_deref(), Some("new\n"));
        assert_eq!(fixture.read("sub").as_deref(), Some("a file now\n"));
        assert_eq!(fixture.read("kept.txt"), None);
        assert_eq!(fixture.read("target/built.bin"), None);
        assert_eq!(
            std::fs::read(fixture.project.join(".git/index")).expect("index"),
            index
        );
        let staged: Vec<String> = snapshot(&fixture.project)
            .into_keys()
            .filter(|path| path.contains(".rune-"))
            .collect();
        assert!(staged.is_empty(), "{staged:?}");
        copy.discard().expect("discard");
    }

    #[test]
    fn a_conflict_or_a_refused_file_brings_nothing_back() {
        let fixture = busy();
        let copy = fixture.make();
        let inside = copy.workspace();
        write(&inside, "edited.txt", "child\n");
        write(&inside, "kept.txt", "child\n");
        write(&inside, "both.txt", "child\n");
        fixture.write("kept.txt", "user\n");
        fixture.write("both.txt", "user\n");
        let before = snapshot(&fixture.project);
        assert_eq!(
            bring(&copy),
            Return::Refused {
                reason: CONFLICT,
                files: vec!["both.txt".to_owned(), "kept.txt".to_owned()],
            }
        );
        let changes = copy.changes().expect("changes");
        let refused = copy
            .bring_back(&changes, &mut |name| name == "edited.txt", &mut |_| {
                panic!("asked to secure files that will not change")
            })
            .expect("refusal");
        assert!(matches!(refused, Return::Refused { files, .. } if files == ["edited.txt"]));
        assert_eq!(snapshot(&fixture.project), before);
        // The same content reached by both is no conflict.
        fixture.write("kept.txt", "child\n");
        fixture.write("both.txt", "child\n");
        assert!(matches!(bring(&copy), Return::Done(done) if done.len() == 1));
        assert_eq!(fixture.read("edited.txt").as_deref(), Some("child\n"));
        copy.discard().expect("discard");
    }

    #[test]
    fn a_failure_on_the_way_puts_every_file_back() {
        let fixture = busy();
        let copy = fixture.make();
        let inside = copy.workspace();
        std::fs::remove_file(inside.join("edited.txt")).expect("remove");
        write(&inside, "kept.txt", "child\n");
        write(&inside, "made/new.txt", "child\n");
        write(&inside, "zz.txt", "child\n");
        let changes = copy.changes().expect("changes");
        // A folder appears where a new file goes, after everything was checked.
        let blocker = fixture.project.join("zz.txt");
        let before = snapshot(&fixture.project);
        let failed = copy.bring_back(&changes, &mut |_| false, &mut |_| {
            write(&blocker, "inside.txt", "user\n");
        });
        assert!(failed.is_err(), "{failed:?}");
        std::fs::remove_dir_all(&blocker).expect("remove");
        assert_eq!(snapshot(&fixture.project), before);
        // A file changes at the last moment.
        let refused = copy
            .bring_back(&changes, &mut |_| false, &mut |_| {
                fixture.write("kept.txt", "user\n");
            })
            .expect("refused");
        assert_eq!(
            refused,
            Return::Refused {
                reason: CONFLICT,
                files: vec!["kept.txt".to_owned()],
            }
        );
        fixture.write("kept.txt", "kept.txt one\n");
        assert_eq!(snapshot(&fixture.project), before);
        copy.discard().expect("discard");
    }

    /// Asks until `held` says yes, for at most five seconds. A program another test
    /// starts shares the locks of this process from its fork to its start, so a copy
    /// nobody holds can look held for a moment.
    fn settled<T>(ask: impl Fn() -> T, held: impl Fn(&T) -> bool) -> T {
        for _ in 0..500 {
            let answer = ask();
            if held(&answer) {
                return answer;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        ask()
    }

    #[test]
    fn copies_left_by_a_crash_go_unless_they_hold_work() {
        let fixture = busy();
        let (unused, worked, living) = (fixture.make(), fixture.make(), fixture.make());
        write(&worked.workspace(), "kept.txt", "not brought back\n");
        let folder = worked.workspace();
        // A process that ends lets go of its locks and removes nothing.
        drop(unused);
        drop(worked);
        assert_eq!(fixture.folders(), 3);
        // A look at them finds the one with work before anything is marked.
        let kept = settled(|| fixture.copies.kept(), |kept| !kept.is_empty());
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert!(kept[0].join("kept.txt").exists());
        let clean_up = || {
            fixture.copies.clean_up().expect("clean up");
            fixture.folders()
        };
        assert_eq!(settled(clean_up, |left| *left == 2), 2);
        assert_eq!(fixture.copies.kept(), kept);
        assert!(living.workspace().join("kept.txt").exists());
        // Also after it was looked at once, and when its own `.git` is gone.
        std::fs::remove_dir_all(folder.join(".git")).expect("remove");
        fixture.copies.clean_up().expect("clean up");
        assert_eq!(
            std::fs::read_to_string(folder.join("kept.txt")).expect("read"),
            "not brought back\n"
        );
        // One that was never finished has no work in it.
        std::fs::create_dir_all(fixture.copies.folder.join("half/files")).expect("folder");
        assert_eq!(settled(clean_up, |left| *left == 2), 2);
        living.discard().expect("discard");
    }

    #[test]
    fn a_copy_can_be_made_again_in_the_same_place() {
        let fixture = busy();
        let copy = fixture.make();
        let (place, folder) = (copy.place().to_owned(), copy.workspace());
        copy.discard().expect("discard");
        fixture.write("later.txt", "later\n");
        let copy = fixture
            .copies
            .make(&fixture.project, "a test", Some(&place), &|| Ok(()))
            .expect("copy");
        assert_eq!(copy.workspace(), folder);
        assert!(folder.join("later.txt").exists());
        assert!(names(&copy).is_empty());
        copy.discard().expect("discard");
    }

    #[test]
    fn a_copy_that_caught_up_brings_back_what_conflicted() {
        let fixture = busy();
        let mut copy = fixture.make();
        let inside = copy.workspace();
        for name in ["edited.txt", "kept.txt", "sub/deep.txt"] {
            write(&inside, name, "child\n");
        }
        fixture.write("edited.txt", "user\n");
        fixture.write("sub/deep.txt", "user\n");
        fixture.write("staged.txt", "user\n");
        fixture.write("later/new.txt", "user\n");
        std::fs::remove_file(fixture.project.join("new/untracked.txt")).expect("remove");
        assert!(matches!(bring(&copy), Return::Refused { .. }));
        let both = copy
            .catch_up(&|name| name == "sub/deep.txt")
            .expect("caught up");
        assert_eq!(both, ["edited.txt", "sub/deep.txt"]);
        let read = |name: &str| std::fs::read_to_string(inside.join(name)).ok();
        // What only the project changed is there, what both did is beside it.
        assert_eq!(read("staged.txt").as_deref(), Some("user\n"));
        assert_eq!(read("later/new.txt").as_deref(), Some("user\n"));
        assert_eq!(read("new/untracked.txt"), None);
        assert_eq!(read("edited.txt").as_deref(), Some("child\n"));
        let version = |name: &str| read(&format!("{PROJECT_VERSIONS}/{name}"));
        assert_eq!(version("edited.txt").as_deref(), Some("user\n"));
        assert_eq!(version("sub/deep.txt"), None);
        write(&inside, "edited.txt", "user and child\n");
        assert!(matches!(bring(&copy), Return::Done(done) if done.len() == 3));
        assert_eq!(
            fixture.read("edited.txt").as_deref(),
            Some("user and child\n")
        );
        assert_eq!(fixture.read("staged.txt").as_deref(), Some("user\n"));
        copy.discard().expect("discard");
    }

    #[test]
    fn a_cancelled_copy_leaves_no_folder() {
        let fixture = busy();
        let error = fixture
            .copies
            .make(&fixture.project, "a test", None, &|| {
                Err(RuneError::new(ErrorCode::Cancelled, "stopped"))
            })
            .expect_err("cancelled");
        assert_eq!(error.code(), ErrorCode::Cancelled);
        assert_eq!(fixture.folders(), 0);
    }

    #[test]
    fn a_path_longer_than_windows_used_to_allow_is_copied_and_comes_back() {
        let fixture = busy();
        let long = format!(
            "{0}/{0}/{0}/{0}/{0}/long.txt",
            "folder-with-a-long-name".repeat(2)
        );
        fixture.write(&long, "long\n");
        let copy = fixture.make();
        write(&copy.workspace(), &long, "longer\n");
        assert_eq!(names(&copy), [(ChangeKind::Modified, long.clone())]);
        assert!(matches!(bring(&copy), Return::Done(done) if done.len() == 1));
        assert_eq!(fixture.read(&long).as_deref(), Some("longer\n"));
        copy.discard().expect("discard");
    }

    #[cfg(unix)]
    #[test]
    fn links_and_modes_survive_and_a_link_in_the_way_is_a_conflict() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let fixture = busy();
        symlink("kept.txt", fixture.project.join("link")).expect("link");
        let script = fixture.project.join("run.sh");
        fixture.write("run.sh", "#!/bin/sh\n");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o750)).expect("mode");
        let copy = fixture.make();
        let inside = copy.workspace();
        assert_eq!(
            std::fs::read_link(inside.join("link"))
                .expect("link")
                .to_str(),
            Some("kept.txt")
        );
        write(&inside, "run.sh", "#!/bin/sh\nexit\n");
        write(&inside, "sub/deep.txt", "child\n");
        assert!(matches!(bring(&copy), Return::Done(done) if done.len() == 2));
        let mode = std::fs::metadata(&script)
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o750);
        write(&inside, "sub/deep.txt", "child again\n");
        // The folder is a link out of the project now.
        let elsewhere = fixture.base.join("elsewhere");
        std::fs::rename(fixture.project.join("sub"), &elsewhere).expect("move");
        symlink(&elsewhere, fixture.project.join("sub")).expect("link");
        assert!(matches!(bring(&copy), Return::Refused { .. }));
        assert_eq!(
            std::fs::read_to_string(elsewhere.join("deep.txt")).expect("read"),
            "child\n"
        );
        copy.discard().expect("discard");
    }
}

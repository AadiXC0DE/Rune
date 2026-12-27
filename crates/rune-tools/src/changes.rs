//! Which files a command changed, found by looking at the workspace before and
//! after it.
//!
//! A command names no paths, so the only record of what it changed is the
//! files themselves. Directory listings give every file's size and times
//! without opening it; only a file whose listing changed is read, and its
//! content is compared with what the git index or an earlier read recorded, so
//! a file rewritten as it was does not count. The checkpoints of a session look
//! at the same files, but through git, which takes several times as long and
//! would hold every command up.
//!
//! Left out are paths git ignores, the output of builds and package managers,
//! which a repository without a `.gitignore` would otherwise report by the
//! hundred, and what this program writes itself, such as the session's log.

/// What one command did to the workspace's files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    /// Files created, changed or deleted, relative to the workspace, sorted.
    pub files: Vec<String>,
    /// The files among them whose text the caller asked to have compared and
    /// that lack a line they had before anything changed them.
    pub rewritten: Vec<String>,
    /// When the last of `files` changed. None when that is not known, as for one that
    /// is gone.
    pub newest: Option<std::time::SystemTime>,
    /// Why `files` may be missing some, when it may.
    pub gap: Option<Gap>,
    /// When the command began and ended, unless something of the session went on beside
    /// it or after it. What changed outside of that was not this command.
    pub ran: Option<(std::time::SystemTime, std::time::SystemTime)>,
}

/// How far behind the clock the time of a file can be that is written now: the time
/// systems give a file moves on in steps.
pub const FILE_CLOCK_STEP: std::time::Duration =
    std::time::Duration::from_millis(if cfg!(windows) { 16 } else { 4 });

/// Why a comparison cannot promise that it saw every change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gap {
    /// The workspace is in no git repository, so what counts as a project file
    /// is not known.
    NoRepository,
    /// The workspace holds more files than a scan reads, or listing them took
    /// too long.
    CutShort,
}

#[cfg(not(target_family = "wasm"))]
pub use native::Watcher;

/// Follows nothing: a page has no workspace on disk and runs no commands.
#[cfg(target_family = "wasm")]
#[derive(Debug)]
pub struct Watcher;

#[cfg(target_family = "wasm")]
impl Watcher {
    #[must_use]
    pub fn new(_root: Option<&camino::Utf8Path>, _keeps_text: fn(&str) -> bool) -> Self {
        Self
    }
    pub fn warm(&mut self) {}
    pub fn settle(&mut self) {}
    pub fn begin(&mut self) {}
    pub fn end(&mut self, _call: &str, _only_checks: bool) {}
    pub fn touched(&mut self, _paths: &[camino::Utf8PathBuf]) {}
    pub fn still_lacks_lines(&mut self, _path: &str) -> bool {
        true
    }
    pub fn by_command(&mut self, _path: &camino::Utf8Path) -> Option<bool> {
        None
    }
    pub fn take(&mut self) -> Vec<(String, Changes)> {
        Vec::new()
    }
}

#[cfg(not(target_family = "wasm"))]
mod native {
    use std::collections::{HashMap, HashSet};
    use std::path::Path;
    use std::sync::{Arc, Condvar, Mutex, PoisonError};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use camino::{Utf8Path, Utf8PathBuf};
    use ignore::gitignore::{Gitignore, GitignoreBuilder};
    use rune_core::git_index::{self, Repository};
    use sha1::Sha1;
    use sha2::{Digest as _, Sha256};

    use super::{Changes, Gap};

    /// Most files one scan lists.
    const MAX_FILES: usize = 250_000;
    /// Longest one scan may take. It runs beside the model's next request, so
    /// this bounds the work rather than the wait.
    const MAX_SCAN: Duration = Duration::from_secs(3);
    /// Most threads that list directories.
    const MAX_THREADS: usize = 8;
    /// Largest file read to tell whether a rewrite changed it.
    const MAX_COMPARED: u64 = 8 * 1024 * 1024;
    /// Largest file whose content is remembered because the index does not
    /// vouch for it, and the most files and bytes read for that per scan.
    const MAX_REMEMBERED: u64 = 1024 * 1024;
    const MAX_REMEMBERED_FILES: usize = 500;
    const MAX_REMEMBERED_BYTES: u64 = 16 * 1024 * 1024;
    /// Longest text kept of a file whose lines are compared.
    const MAX_TEXT: u64 = 256 * 1024;
    /// How far a file's time may lie before a command started and still be the
    /// command's: file systems round times down, some of them to two seconds.
    const CLOCK_SLACK: Duration = Duration::from_secs(2);
    /// Longest `git` may take to print one file's earlier text.
    const GIT_LIMIT: Duration = Duration::from_secs(5);
    /// Directories that hold only what a tool can make again.
    const GENERATED: &[&str] = &["__pycache__", "node_modules"];
    /// Files that mark the directory they are in as one of those: a cache,
    /// such as cargo's `target`, and a Python environment.
    const GENERATED_MARKS: &[&str] = &["CACHEDIR.TAG", "pyvenv.cfg"];

    /// How long no other scan is tried of a workspace whose last was cut short.
    /// It may have been a busy machine rather than a large workspace.
    const RETRY_AFTER: Duration = Duration::from_secs(600);

    /// Workspaces whose scan was cut short, and when. Each turn starts without a
    /// listing, so without this the first command of every turn would wait for a
    /// scan that cannot finish.
    static TOO_LARGE: Mutex<Vec<(Utf8PathBuf, Instant)>> = Mutex::new(Vec::new());

    /// Follows the files of one workspace through a turn's commands.
    ///
    /// Each comparison runs on a thread of its own and is waited for only when
    /// something else is about to change files or its result is asked for, so a
    /// command's result reaches the model at once. The state a comparison ends
    /// with is where the next one starts, which leaves one scan per command.
    #[derive(Debug)]
    pub struct Watcher {
        tree: Option<Box<Tree>>,
        running: Option<Running>,
        done: Vec<(String, Changes)>,
        started: SystemTime,
        /// Whether a background command may have changed files since the last
        /// scan, which are then this session's changes too.
        background: bool,
        generation: u64,
    }

    #[derive(Debug)]
    struct Running {
        /// The call the comparison is for, with when its command began and ended; none
        /// for the first scan of a turn.
        call: Option<Call>,
        worker: JoinHandle<(Box<Tree>, Changes)>,
    }

    /// A call whose command is compared.
    type Call = (String, Option<(SystemTime, SystemTime)>);

    impl Watcher {
        /// Follows the files under `root`; without one, every comparison says
        /// that it saw nothing. `keeps_text` picks the files whose lines are
        /// compared for [`Changes::rewritten`].
        #[must_use]
        pub fn new(root: Option<&Utf8Path>, keeps_text: fn(&str) -> bool) -> Self {
            let tree = root.map(|root| {
                let root = camino::absolute_utf8(root).unwrap_or_else(|_| root.to_owned());
                Box::new(Tree::new(&root, keeps_text))
            });
            Self {
                tree,
                running: None,
                done: Vec::new(),
                started: SystemTime::now(),
                background: false,
                generation: crate::shell::background().1,
            }
        }

        /// Starts the first scan without waiting for it.
        pub fn warm(&mut self) {
            if self.running.is_none() && self.tree.as_ref().is_some_and(|tree| tree.needs_scan()) {
                self.spawn(None, |tree| {
                    tree.scan_first();
                    Changes::default()
                });
            }
        }

        /// Waits for the running comparison. Called before anything that
        /// changes files, whose changes it would otherwise see.
        pub fn settle(&mut self) {
            let Some(running) = self.running.take() else {
                return;
            };
            let changes = match running.worker.join() {
                Ok((tree, changes)) => {
                    self.tree = Some(tree);
                    changes
                }
                // The scan died with its state, so nothing more is known.
                Err(_) => cut_short(),
            };
            self.push(running.call, changes);
        }

        fn push(&mut self, call: Option<Call>, changes: Changes) {
            if let Some((call, ran)) = call {
                self.done.push((call, Changes { ran, ..changes }));
            }
        }

        /// Notes the workspace as it is before a command runs.
        pub fn begin(&mut self) {
            self.warm();
            self.settle();
            let (alive, generation) = crate::shell::background();
            self.background = alive > 0 || generation != self.generation;
            self.started = SystemTime::now();
        }

        /// Starts comparing the workspace with what [`Self::begin`] noted, for
        /// the command of `call`. One that `only_checks` is listed with what changed
        /// meanwhile, and is not taken to have changed what was there before.
        pub fn end(&mut self, call: &str, only_checks: bool) {
            let began = self.generation;
            let (alive, generation) = crate::shell::background();
            self.generation = generation;
            let since = (!self.background).then_some(self.started);
            let alone = since.filter(|_| alive == 0 && generation == began);
            let ran = alone.map(|since| (since, SystemTime::now()));
            let call = (call.to_owned(), ran);
            self.spawn(Some(call), move |tree| tree.compare(since, only_checks));
        }

        /// Takes files another tool just changed as they are now, so that the
        /// next command is not taken to have changed them.
        pub fn touched(&mut self, paths: &[Utf8PathBuf]) {
            self.settle();
            if let Some(tree) = &mut self.tree {
                tree.touched(paths);
            }
        }

        /// Whether a file lacks a line now that it had before the first change to it, by a
        /// command or an edit. True when that cannot be told.
        pub fn still_lacks_lines(&mut self, path: &str) -> bool {
            self.settle();
            self.tree.as_ref().is_none_or(|tree| {
                tree.files.is_none() || !tree.first.contains_key(path) || tree.loses_lines(path)
            })
        }

        /// Whether a file is as a command of this turn left it, or gone as it left it.
        /// `None` when none changed it, as far as is known.
        pub fn by_command(&mut self, path: &Utf8Path) -> Option<bool> {
            self.settle();
            let tree = self.tree.as_ref()?;
            let relative = path.strip_prefix(&tree.root).ok()?;
            let relative = relative.as_str().replace('\\', "/");
            if !tree.commands.contains(&relative) {
                return None;
            }
            let theirs = !tree.others.contains(&relative);
            let (directory, name) = relative.rsplit_once('/').unwrap_or(("", &relative));
            let listed = tree.files.as_ref()?.get(directory);
            let was = listed.and_then(|files| files.iter().find(|(known, _)| known == name));
            let stamp = std::fs::symlink_metadata(path)
                .ok()
                .map(|now| Stamp::of(&now));
            Some(theirs && was.map(|(_, was)| *was) == stamp)
        }

        /// Returns the comparisons finished since the last call, each with the
        /// call it was for, after waiting for the one still running.
        pub fn take(&mut self) -> Vec<(String, Changes)> {
            self.settle();
            std::mem::take(&mut self.done)
        }

        fn spawn(
            &mut self,
            call: Option<Call>,
            work: impl FnOnce(&mut Tree) -> Changes + Send + 'static,
        ) {
            let Some(mut tree) = self.tree.take() else {
                self.push(call, cut_short());
                return;
            };
            let worker = std::thread::Builder::new()
                .name("rune-changes".to_owned())
                .spawn(move || {
                    let changes = work(&mut tree);
                    (tree, changes)
                });
            match worker {
                Ok(worker) => self.running = Some(Running { call, worker }),
                Err(_) => self.push(call, cut_short()),
            }
        }
    }

    fn too_large() -> std::sync::MutexGuard<'static, Vec<(Utf8PathBuf, Instant)>> {
        TOO_LARGE.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn cut_short() -> Changes {
        Changes {
            gap: Some(Gap::CutShort),
            ..Changes::default()
        }
    }

    /// The files of a workspace as last scanned, and what their content was.
    #[derive(Debug)]
    struct Tree {
        root: Utf8PathBuf,
        keeps_text: fn(&str) -> bool,
        repository: Option<Repository>,
        index: Option<Index>,
        files: Option<Listing>,
        /// When the last scan began, less [`CLOCK_SLACK`]: a file changed right
        /// after it can carry a time from before it.
        scanned: (u64, u32),
        /// Content of the files the index does not vouch for.
        known: HashMap<String, Known>,
        /// What the changed files that are compared by line held before.
        first: HashMap<String, First>,
        /// This program's own directories, when they lie in the workspace, as
        /// they do when that is the user's home.
        own: Vec<String>,
        /// The files commands changed, and those of them somebody else has since.
        commands: HashSet<String>,
        others: HashSet<String>,
        /// Set once a scan was cut short. The next would be too, so none is
        /// made for the rest of the turn, nor for [`RETRY_AFTER`].
        cut: bool,
        /// [`MAX_FILES`], lower in tests.
        max_files: usize,
    }

    /// The files of each directory, by its path relative to the root.
    type Listing = HashMap<String, Vec<(String, Stamp)>>;

    /// What a directory listing says about a file.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Stamp {
        len: u64,
        /// Modification time as seconds and nanoseconds since 1970.
        modified: (u64, u32),
        link: bool,
        executable: bool,
        /// The inode, where a listing has one.
        inode: u64,
        /// When the file last changed in any way, or was created where that is
        /// all the platform lists. Unlike the modification time, a command
        /// that copies or unpacks a file cannot put it back.
        arrived: (u64, u32),
    }

    impl Stamp {
        fn of(metadata: &std::fs::Metadata) -> Self {
            #[cfg(unix)]
            let (executable, inode, arrived) = {
                use std::os::unix::fs::MetadataExt as _;
                let changed = (
                    u64::try_from(metadata.ctime()).unwrap_or(0),
                    u32::try_from(metadata.ctime_nsec()).unwrap_or(0),
                );
                (metadata.mode() & 0o111 != 0, metadata.ino(), changed)
            };
            #[cfg(not(unix))]
            let (executable, inode, arrived) = (
                false,
                0,
                since_epoch(metadata.created().unwrap_or(UNIX_EPOCH)),
            );
            Self {
                len: metadata.len(),
                modified: since_epoch(metadata.modified().unwrap_or(UNIX_EPOCH)),
                link: metadata.is_symlink(),
                executable,
                inode,
                arrived,
            }
        }
    }

    fn since_epoch(time: SystemTime) -> (u64, u32) {
        time.duration_since(UNIX_EPOCH)
            .map_or((0, 0), |age| (age.as_secs(), age.subsec_nanos()))
    }

    /// What a file held before the first change to it that was seen.
    #[derive(Debug)]
    enum First {
        /// It was not there.
        Absent,
        Text(String),
        Unknown,
    }

    /// The remembered content of a file, as it was at `stamp`.
    #[derive(Debug)]
    struct Known {
        stamp: Stamp,
        /// None when the file was too large to read, or one too many.
        digest: Option<[u8; 32]>,
        /// The text of a file whose lines are compared.
        text: Option<String>,
    }

    impl Tree {
        fn new(root: &Utf8Path, keeps_text: fn(&str) -> bool) -> Self {
            Self {
                root: root.to_owned(),
                keeps_text,
                repository: Repository::find(root),
                index: None,
                files: None,
                scanned: (0, 0),
                known: HashMap::new(),
                first: HashMap::new(),
                own: own_directories(root),
                commands: HashSet::new(),
                others: HashSet::new(),
                cut: too_large()
                    .iter()
                    .any(|(known, at)| known == root && at.elapsed() < RETRY_AFTER),
                max_files: MAX_FILES,
            }
        }

        fn needs_scan(&self) -> bool {
            self.files.is_none() && !self.cut
        }

        fn scan_first(&mut self) {
            self.index = self.repository.as_ref().and_then(Index::read);
            self.files = self.list();
            self.remember();
        }

        /// Compares the workspace with the last scan and keeps the new one.
        ///
        /// A file that changed after the last scan but before `since` was
        /// changed by someone else between two commands and is left out.
        fn compare(&mut self, since: Option<SystemTime>, only_checks: bool) -> Changes {
            let Some(before) = self.files.take() else {
                return cut_short();
            };
            let scanned = self.scanned;
            let Some(after) = self.list() else {
                return cut_short();
            };
            let mut changes = Changes {
                gap: self.repository.is_none().then_some(Gap::NoRepository),
                ..Changes::default()
            };
            // A moved file keeps its times, so it is told by the one that left.
            let mut left: HashSet<(u64, (u64, u32))> = HashSet::new();
            for (directory, files) in &before {
                let now = after.get(directory).map_or(&[][..], Vec::as_slice);
                if now == files.as_slice() {
                    continue;
                }
                let now: HashSet<&str> = now.iter().map(|(name, _)| name.as_str()).collect();
                for (name, stamp) in files {
                    if now.contains(name.as_str()) {
                        continue;
                    }
                    let path = join(directory, name);
                    // A file that is still there was only hidden from the
                    // scan, by a new ignore rule for example.
                    if std::fs::symlink_metadata(self.root.join(&path)).is_ok() {
                        continue;
                    }
                    left.insert((stamp.len, stamp.modified));
                    self.note_first(&path, Some(*stamp));
                    if self.loses_lines(&path) {
                        changes.rewritten.push(path.clone());
                    }
                    self.others.remove(&path);
                    self.commands.insert(path.clone());
                    changes.files.push(path);
                }
            }
            let gone = !changes.files.is_empty();
            // The newest of the files, and the oldest, which tells of one that was given
            // an earlier time.
            let mut times: Option<((u64, u32), (u64, u32))> = None;
            let started = since.map(since_epoch);
            let since = since
                .and_then(|started| started.checked_sub(CLOCK_SLACK))
                .map(since_epoch);
            let by_others = |stamp: &Stamp| {
                let last = stamp.modified.max(stamp.arrived);
                since.is_some_and(|since| (scanned..since).contains(&last))
                    && !left.contains(&(stamp.len, stamp.modified))
            };
            for (directory, files) in &after {
                let earlier = before.get(directory).map_or(&[][..], Vec::as_slice);
                if earlier == files.as_slice() {
                    continue;
                }
                let earlier: HashMap<&str, Stamp> = earlier
                    .iter()
                    .map(|(name, stamp)| (name.as_str(), *stamp))
                    .collect();
                for (name, stamp) in files {
                    let path = join(directory, name);
                    let old = earlier.get(name.as_str()).copied();
                    if old == Some(*stamp) {
                        continue;
                    }
                    if by_others(stamp) {
                        self.others.insert(path);
                        continue;
                    }
                    if old.is_some_and(|old| !self.differs(&path, old, *stamp)) {
                        continue;
                    }
                    if only_checks && old.is_some() {
                        self.commands.remove(&path);
                    } else {
                        self.others.remove(&path);
                        self.commands.insert(path.clone());
                    }
                    let last = stamp.modified.max(stamp.arrived);
                    times = Some(times.map_or((last, last), |(newest, oldest)| {
                        (newest.max(last), oldest.min(last))
                    }));
                    self.note_first(&path, old);
                    if self.loses_lines(&path) {
                        changes.rewritten.push(path.clone());
                    }
                    changes.files.push(path);
                }
            }
            changes.newest = times
                .filter(|(_, oldest)| {
                    // Older than the command by more than a step of the clock.
                    let step = |time: (u64, u32)| {
                        UNIX_EPOCH
                            .checked_add(Duration::new(time.0, time.1))
                            .and_then(|time| time.checked_add(super::FILE_CLOCK_STEP))
                            .map(since_epoch)
                    };
                    !gone && started.is_some_and(|started| step(*oldest) >= Some(started))
                })
                .and_then(|(newest, _)| UNIX_EPOCH.checked_add(Duration::new(newest.0, newest.1)));
            changes.files.sort_unstable();
            changes.rewritten.sort_unstable();
            self.files = Some(after);
            if let Some(repository) = &self.repository
                && self.index.as_ref().map(|index| index.stamp) != index_stamp(repository)
            {
                self.index = Index::read(repository);
            }
            self.remember();
            changes
        }

        /// Whether a file listed differently also has other content. A file
        /// that cannot be compared counts as changed.
        fn differs(&self, path: &str, old: Stamp, new: Stamp) -> bool {
            if old.len != new.len
                || old.link != new.link
                || old.executable != new.executable
                || new.len > MAX_COMPARED
            {
                return true;
            }
            let Some(content) = read(&self.root.join(path), new) else {
                return true;
            };
            if let Some(entry) = self.vouched(path, old) {
                return !entry.holds(&content);
            }
            self.known
                .get(path)
                .filter(|known| known.stamp == old)
                .and_then(|known| known.digest)
                .is_none_or(|digest| digest != <[u8; 32]>::from(Sha256::digest(&content)))
        }

        /// Notes what a file that is compared by line held before the first change to it
        /// that was seen, given its stamp then. `None` for a file that was not there.
        fn note_first(&mut self, path: &str, old: Option<Stamp>) {
            if !(self.keeps_text)(path) || self.first.contains_key(path) {
                return;
            }
            let first = match old {
                None => First::Absent,
                Some(old) => self.text_at(path, old).map_or(First::Unknown, First::Text),
            };
            self.first.insert(path.to_owned(), first);
        }

        /// The text of a file as it was listed as `stamp`, where that is known.
        fn text_at(&self, path: &str, stamp: Stamp) -> Option<String> {
            if let Some(entry) = self.vouched(path, stamp) {
                crate::git_diff::git_output(
                    &self.root,
                    &["cat-file", "blob", &entry.id_hex()],
                    GIT_LIMIT,
                )
            } else {
                self.known
                    .get(path)
                    .filter(|known| known.stamp == stamp)
                    .and_then(|known| known.text.clone())
            }
        }

        /// Whether a file that is compared by line no longer has every line, in order, that
        /// it had before the first change to it. Lines that were only added since, and
        /// changed again, are nobody's loss.
        fn loses_lines(&self, path: &str) -> bool {
            let earlier = match self.first.get(path) {
                None | Some(First::Absent) => return false,
                Some(First::Unknown) => return true,
                Some(First::Text(text)) => text,
            };
            let Ok(now) = std::fs::read_to_string(self.root.join(path)) else {
                return true;
            };
            let mut now = now.lines();
            !earlier.lines().all(|line| now.any(|other| other == line))
        }

        /// The index entry that says what a file held when it was listed as
        /// `stamp`.
        fn vouched(&self, path: &str, stamp: Stamp) -> Option<&Entry> {
            let index = self.index.as_ref()?;
            index
                .files
                .get(path)
                .filter(|entry| entry.vouches(stamp, index.stamp))
        }

        /// Reads the files the index does not vouch for, which are the ones
        /// changed since the last commit or never added.
        fn remember(&mut self) {
            let mut earlier = std::mem::take(&mut self.known);
            let mut known = HashMap::new();
            let (mut bytes, mut count) = (0_u64, 0_usize);
            for (directory, files) in self.files.iter().flatten() {
                for (name, stamp) in files {
                    let path = join(directory, name);
                    if self.vouched(&path, *stamp).is_some() {
                        continue;
                    }
                    let kept = earlier.remove(&path).filter(|kept| kept.stamp == *stamp);
                    let kept = kept.unwrap_or_else(|| {
                        let within = count < MAX_REMEMBERED_FILES
                            && bytes.saturating_add(stamp.len) <= MAX_REMEMBERED_BYTES;
                        let known = self.known_now(&path, *stamp, within);
                        if known.digest.is_some() {
                            bytes = bytes.saturating_add(stamp.len);
                            count = count.saturating_add(1);
                        }
                        known
                    });
                    known.insert(path, kept);
                }
            }
            self.known = known;
        }

        /// What a file holds now, read only when `within` the scan's limits.
        fn known_now(&self, path: &str, stamp: Stamp, within: bool) -> Known {
            let content = (within && stamp.len <= MAX_REMEMBERED)
                .then(|| read(&self.root.join(path), stamp))
                .flatten();
            Known {
                stamp,
                digest: content
                    .as_ref()
                    .map(|content| Sha256::digest(content).into()),
                text: content
                    .filter(|_| stamp.len <= MAX_TEXT && (self.keeps_text)(path))
                    .and_then(|content| String::from_utf8(content).ok()),
            }
        }

        /// Notes files another tool changed, as they are now.
        fn touched(&mut self, paths: &[Utf8PathBuf]) {
            let Some(mut files) = self.files.take() else {
                return;
            };
            for path in paths {
                let Ok(relative) = path.strip_prefix(&self.root) else {
                    continue;
                };
                let relative = relative.as_str().replace('\\', "/");
                let (directory, name) = relative.rsplit_once('/').unwrap_or(("", &relative));
                let listed = files.entry(directory.to_owned()).or_default();
                let old = listed
                    .iter()
                    .find(|(known, _)| known == name)
                    .map(|(_, stamp)| *stamp);
                self.note_first(&relative, old);
                listed.retain(|(known, _)| known != name);
                if let Ok(metadata) = std::fs::symlink_metadata(path) {
                    let stamp = Stamp::of(&metadata);
                    listed.push((name.to_owned(), stamp));
                    rune_core::sort::by(listed, |left, right| left.0.cmp(&right.0));
                    let known = self.known_now(&relative, stamp, true);
                    self.known.insert(relative, known);
                }
            }
            self.files = Some(files);
        }

        /// Lists every project file, or nothing when that takes too long.
        fn list(&mut self) -> Option<Listing> {
            // An empty listing of a root that cannot be read would look like a
            // workspace whose every file was deleted.
            if self.cut || std::fs::read_dir(&self.root).is_err() {
                self.cut = true;
                return None;
            }
            let now = SystemTime::now();
            self.scanned = since_epoch(now.checked_sub(CLOCK_SLACK).unwrap_or(now));
            let walk = Walk {
                root: &self.root,
                index: self.index.as_ref(),
                own: &self.own,
                in_repository: self.repository.is_some(),
                max_files: self.max_files,
                deadline: Instant::now().checked_add(MAX_SCAN),
                queue: Mutex::new(Queue {
                    waiting: vec![Job {
                        directory: String::new(),
                        ignored: false,
                        rules: outer_rules(self.repository.as_ref(), &self.root),
                    }],
                    busy: 0,
                    files: 0,
                    stopped: false,
                }),
                changed: Condvar::new(),
            };
            let threads = std::thread::available_parallelism()
                .map_or(1, std::num::NonZero::get)
                .min(MAX_THREADS);
            let mut listing = Listing::new();
            std::thread::scope(|scope| {
                let workers: Vec<_> = (1..threads)
                    .map_while(|_| {
                        std::thread::Builder::new()
                            .spawn_scoped(scope, || walk.run())
                            .ok()
                    })
                    .collect();
                listing.extend(walk.run());
                for worker in workers {
                    match worker.join() {
                        Ok(part) => listing.extend(part),
                        Err(_) => walk.queue().stopped = true,
                    }
                }
            });
            if walk.queue().stopped {
                self.cut = true;
                let mut known = too_large();
                known.retain(|(root, _)| *root != self.root);
                known.push((self.root.clone(), Instant::now()));
                return None;
            }
            Some(listing)
        }
    }

    /// One listing of the workspace, shared by the threads that make it.
    struct Walk<'a> {
        root: &'a Utf8Path,
        index: Option<&'a Index>,
        own: &'a [String],
        in_repository: bool,
        max_files: usize,
        deadline: Option<Instant>,
        queue: Mutex<Queue>,
        changed: Condvar,
    }

    struct Queue {
        waiting: Vec<Job>,
        /// Directories being listed, which may add more.
        busy: usize,
        files: usize,
        stopped: bool,
    }

    struct Job {
        directory: String,
        /// Set for an ignored directory listed for the tracked files in it.
        ignored: bool,
        rules: Option<Arc<Rules>>,
    }

    /// The ignore rules that apply in a directory, the nearest first.
    struct Rules {
        own: Gitignore,
        outer: Option<Arc<Rules>>,
    }

    impl Walk<'_> {
        fn queue(&self) -> std::sync::MutexGuard<'_, Queue> {
            self.queue.lock().unwrap_or_else(PoisonError::into_inner)
        }

        /// Lists directories until none is left or a limit is reached.
        fn run(&self) -> Listing {
            let mut listing = Listing::new();
            let mut queue = self.queue();
            loop {
                if queue.stopped {
                    break;
                }
                let Some(job) = queue.waiting.pop() else {
                    if queue.busy == 0 {
                        break;
                    }
                    queue = self
                        .changed
                        .wait(queue)
                        .unwrap_or_else(PoisonError::into_inner);
                    continue;
                };
                queue.busy = queue.busy.saturating_add(1);
                drop(queue);
                let (files, below) = self.list(&job);
                queue = self.queue();
                queue.busy = queue.busy.saturating_sub(1);
                queue.files = queue.files.saturating_add(files.len());
                queue.waiting.extend(below);
                queue.stopped |= queue.files > self.max_files
                    || self
                        .deadline
                        .is_some_and(|deadline| Instant::now() >= deadline);
                self.changed.notify_all();
                if !files.is_empty() {
                    listing.insert(job.directory, files);
                }
            }
            drop(queue);
            self.changed.notify_all();
            listing
        }

        /// The project files of one directory, and the directories below it.
        fn list(&self, job: &Job) -> (Vec<(String, Stamp)>, Vec<Job>) {
            let path = self.root.join(&job.directory);
            let Ok(entries) = std::fs::read_dir(&path) else {
                return (Vec::new(), Vec::new());
            };
            let mut found = Vec::new();
            let (mut own_rules, mut repository, mut generated) = (false, false, false);
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                match name.as_str() {
                    ".git" => {
                        repository = true;
                        continue;
                    }
                    ".gitignore" => own_rules = true,
                    name if GENERATED_MARKS.contains(&name) => generated = true,
                    _ => {}
                }
                found.push((name, entry));
            }
            let inner = !job.directory.is_empty();
            let holds_tracked = || {
                self.index
                    .is_some_and(|index| index.directories.contains(&job.directory))
            };
            if inner && generated && !holds_tracked() {
                return (Vec::new(), Vec::new());
            }
            // Another repository inside this one is one thing to git, unless
            // it is a submodule, whose files belong to the project.
            if inner && repository && self.in_repository && !holds_tracked() {
                let stamp = Stamp {
                    len: 0,
                    modified: (0, 0),
                    link: false,
                    executable: false,
                    inode: 0,
                    arrived: (0, 0),
                };
                return (vec![(String::new(), stamp)], Vec::new());
            }
            let rules = if own_rules {
                Some(Arc::new(Rules {
                    own: ignore_file(&path, &path.join(".gitignore")),
                    outer: job.rules.clone(),
                }))
            } else {
                job.rules.clone()
            };
            let mut files = Vec::with_capacity(found.len());
            let mut below = Vec::new();
            for (name, entry) in found {
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                let relative = join(&job.directory, &name);
                if kind.is_dir() {
                    // Outside a repository, as in a home directory, hidden
                    // directories hold what other programs write all the time.
                    if self.own.contains(&relative)
                        || (!self.in_repository && name.starts_with('.'))
                    {
                        continue;
                    }
                    let tracked = self
                        .index
                        .is_some_and(|index| index.directories.contains(&relative));
                    let ignored = job.ignored
                        || GENERATED.contains(&name.as_str())
                        || ignored(rules.as_deref(), &entry.path(), true);
                    if tracked || !ignored {
                        below.push(Job {
                            directory: relative,
                            ignored,
                            rules: rules.clone(),
                        });
                    }
                } else if kind.is_file() || kind.is_symlink() {
                    let tracked = self
                        .index
                        .is_some_and(|index| index.files.contains_key(&relative));
                    if (tracked
                        || !(job.ignored || ignored(rules.as_deref(), &entry.path(), false)))
                        && let Ok(metadata) = entry.metadata()
                    {
                        files.push((name, Stamp::of(&metadata)));
                    }
                }
            }
            rune_core::sort::by(&mut files, |left, right| left.0.cmp(&right.0));
            (files, below)
        }
    }

    /// Where this process keeps its configuration, state and data, for the ones
    /// below `root`.
    fn own_directories(root: &Utf8Path) -> Vec<String> {
        let paths = rune_core::paths::Paths::from_process();
        let real = root.canonicalize_utf8();
        [paths.config_root, paths.state_root, paths.data_root]
            .into_iter()
            .filter_map(|own| {
                let below = own.strip_prefix(root).map(ToOwned::to_owned).or_else(|_| {
                    let (Ok(own), Ok(root)) = (own.canonicalize_utf8(), &real) else {
                        return Err(());
                    };
                    own.strip_prefix(root)
                        .map(ToOwned::to_owned)
                        .map_err(|_| ())
                });
                let below = below.ok()?.as_str().replace('\\', "/");
                (!below.is_empty()).then_some(below)
            })
            .collect()
    }

    /// Whether the nearest rule that names a path ignores it.
    fn ignored(mut rules: Option<&Rules>, path: &Path, directory: bool) -> bool {
        while let Some(level) = rules {
            let matched = level.own.matched(path, directory);
            if !matched.is_none() {
                return matched.is_ignore();
            }
            rules = level.outer.as_deref();
        }
        false
    }

    /// Reads one ignore file, whose patterns are relative to `base`.
    fn ignore_file(base: &Utf8Path, file: &Utf8Path) -> Gitignore {
        let mut builder = GitignoreBuilder::new(base);
        // A pattern that does not parse is left out, as git does.
        let _ = builder.add(file);
        builder.build().unwrap_or_else(|_| Gitignore::empty())
    }

    /// The rules from outside the workspace: the user's own, the repository's
    /// `info/exclude` and the `.gitignore` files above the workspace.
    fn outer_rules(repository: Option<&Repository>, root: &Utf8Path) -> Option<Arc<Rules>> {
        let repository = repository?;
        let mut levels = vec![
            Gitignore::global().0,
            ignore_file(
                &repository.root,
                &repository.common.join("info").join("exclude"),
            ),
        ];
        let mut above: Vec<&Utf8Path> = root
            .ancestors()
            .skip(1)
            .take_while(|directory| directory.starts_with(&repository.root))
            .collect();
        above.reverse();
        levels.extend(
            above
                .into_iter()
                .map(|directory| ignore_file(directory, &directory.join(".gitignore"))),
        );
        levels
            .into_iter()
            .filter(|rules| !rules.is_empty())
            .fold(None, |outer, own| Some(Arc::new(Rules { own, outer })))
    }

    fn join(directory: &str, name: &str) -> String {
        if directory.is_empty() {
            name.to_owned()
        } else {
            format!("{directory}/{name}")
        }
    }

    /// The bytes of a file, or the target of a link.
    fn read(path: &Utf8Path, stamp: Stamp) -> Option<Vec<u8>> {
        if stamp.link {
            let target = std::fs::read_link(path).ok()?;
            return Some(target.to_string_lossy().into_owned().into_bytes());
        }
        std::fs::read(path).ok()
    }

    /// The index file's length and time, which every write to it changes.
    fn index_stamp(repository: &Repository) -> Option<(u64, (u64, u32))> {
        let metadata = std::fs::metadata(repository.directory.join("index")).ok()?;
        Some((metadata.len(), since_epoch(metadata.modified().ok()?)))
    }

    /// The tracked files below the workspace, as git's index records them.
    #[derive(Debug)]
    struct Index {
        files: HashMap<String, Entry>,
        /// Directories that hold tracked files, submodules included.
        directories: HashSet<String>,
        stamp: (u64, (u64, u32)),
    }

    /// One tracked file: what it held and how it was listed at the time.
    #[derive(Debug)]
    struct Entry {
        modified: (u64, u32),
        len: u32,
        /// The object id, 20 bytes for SHA-1 and 32 for SHA-256.
        id: Vec<u8>,
    }

    impl Entry {
        /// Whether a file listed as `stamp` holds what this entry records.
        ///
        /// A file modified as late as the index was written may have changed
        /// again within the same tick of the clock, so it is not vouched for.
        fn vouches(&self, stamp: Stamp, index: (u64, (u64, u32))) -> bool {
            let written = index.1;
            let same_time = self.modified == stamp.modified && self.modified < written;
            // Some builds of git record whole seconds.
            let same_second = self.modified.1 == 0
                && self.modified.0 == stamp.modified.0
                && self.modified.0 < written.0;
            (same_time || same_second) && u64::from(self.len) == stamp.len
        }

        /// Whether `content` is what the entry records, with the line ends of
        /// the working tree or the ones git stores.
        fn holds(&self, content: &[u8]) -> bool {
            if self.is_blob(content) {
                return true;
            }
            let mut stored = Vec::with_capacity(content.len());
            for (at, byte) in content.iter().enumerate() {
                if *byte != b'\r' || content.get(at.saturating_add(1)) != Some(&b'\n') {
                    stored.push(*byte);
                }
            }
            stored.len() != content.len() && self.is_blob(&stored)
        }

        fn is_blob(&self, content: &[u8]) -> bool {
            let header = format!("blob {}\0", content.len());
            if self.id.len() == 32 {
                let hash = Sha256::new().chain_update(&header).chain_update(content);
                hash.finalize().as_slice() == self.id
            } else {
                let hash = Sha1::new().chain_update(&header).chain_update(content);
                hash.finalize().as_slice() == self.id
            }
        }

        fn id_hex(&self) -> String {
            use std::fmt::Write as _;
            self.id.iter().fold(String::new(), |mut hex, byte| {
                let _ = write!(hex, "{byte:02x}");
                hex
            })
        }
    }

    impl Index {
        /// Reads a repository's index. None when it has none or uses a form
        /// this does not read, in which case nothing is vouched for.
        fn read(repository: &Repository) -> Option<Self> {
            let stamp = index_stamp(repository)?;
            let bytes = std::fs::read(repository.directory.join("index")).ok()?;
            // The object format is recorded elsewhere; only the right width
            // makes every entry readable.
            let entries = git_index::parse(&bytes, 20).or_else(|| git_index::parse(&bytes, 32))?;
            let mut index = Self {
                files: HashMap::with_capacity(entries.len()),
                directories: HashSet::new(),
                stamp,
            };
            for tracked in entries {
                let Some(path) = tracked.path.strip_prefix(&repository.prefix) else {
                    continue;
                };
                if tracked.mode() == git_index::SUBMODULE {
                    index.add_directories(path);
                    index.directories.insert(path.to_owned());
                    continue;
                }
                index.add_directories(path);
                let entry = Entry {
                    modified: tracked.modified(),
                    len: tracked.len(),
                    id: tracked.id.clone(),
                };
                index.files.insert(path.to_owned(), entry);
            }
            Some(index)
        }

        /// Notes every directory above `path`.
        fn add_directories(&mut self, path: &str) {
            let mut rest = path;
            while let Some((directory, _)) = rest.rsplit_once('/') {
                if !self.directories.insert(directory.to_owned()) {
                    break;
                }
                rest = directory;
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn git(root: &Utf8Path, arguments: &[&str]) {
            let output = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
                .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
                .args(arguments)
                .current_dir(root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("git runs");
            assert!(output.status.success(), "git {arguments:?}: {output:?}");
        }

        /// Writes a file, and returns once another write would carry a later
        /// time. The clock files are stamped with moves in steps of up to 16 ms,
        /// and two writes within one step are listed alike.
        fn write(root: &Utf8Path, path: &str, text: &str) {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
            std::fs::write(&path, text).expect("write");
            let time = |path: &Path| {
                let metadata = std::fs::metadata(path).expect("metadata");
                metadata.modified().expect("time")
            };
            let written = time(path.as_std_path());
            let probe = tempfile::NamedTempFile::new().expect("probe");
            while time(probe.path()) <= written {
                std::thread::sleep(Duration::from_millis(1));
                std::fs::write(probe.path(), "x").expect("probe");
            }
        }

        /// Files old enough that the index written after them vouches for them.
        fn age(root: &Utf8Path, path: &str) {
            let past = SystemTime::now()
                .checked_sub(Duration::from_secs(3600))
                .expect("an hour ago");
            std::fs::File::options()
                .write(true)
                .open(root.join(path))
                .and_then(|file| file.set_modified(past))
                .expect("age");
        }

        fn directory() -> (tempfile::TempDir, Utf8PathBuf) {
            let dir = tempfile::tempdir().expect("tempdir");
            let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("UTF-8 path");
            (dir, root)
        }

        fn is_test(path: &str) -> bool {
            path.starts_with("tests/")
        }

        fn repository(files: &[(&str, &str)]) -> (tempfile::TempDir, Utf8PathBuf) {
            let (dir, root) = directory();
            git(&root, &["init", "-q"]);
            for (path, text) in files {
                write(&root, path, text);
                age(&root, path);
            }
            git(&root, &["add", "-A"]);
            git(&root, &["commit", "-qm", "start"]);
            (dir, root)
        }

        /// What `command` changes in a workspace, by itself.
        fn changed(root: &Utf8Path, command: impl FnOnce()) -> Changes {
            let mut watcher = Watcher::new(Some(root), is_test);
            changed_in(&mut watcher, command)
        }

        fn changed_in(watcher: &mut Watcher, command: impl FnOnce()) -> Changes {
            watcher.begin();
            command();
            watcher.end("call", false);
            let mut done = watcher.take();
            assert_eq!(done.len(), 1);
            let changes = done.remove(0).1;
            // Not known while another test has something in the background.
            assert!(changes.ran.is_none_or(|(began, ended)| began <= ended));
            Changes {
                ran: None,
                ..changes
            }
        }

        /// Of what a test run finds changed only the new files count as made by it: who
        /// saves a source meanwhile is most likely its owner.
        #[test]
        fn a_command_that_only_checks_changed_no_file_that_was_there() {
            let (_dir, root) = repository(&[
                (
                    "a.rs", "one
",
                ),
                (
                    "b.rs", "one
",
                ),
            ]);
            let mut watcher = Watcher::new(Some(&root), is_test);
            watcher.begin();
            write(
                &root, "a.rs", "saved
",
            );
            write(
                &root,
                "report.xml",
                "made
",
            );
            watcher.end("call", true);
            let by_command =
                |watcher: &mut Watcher, name: &str| watcher.by_command(&root.join(name));
            assert_eq!(by_command(&mut watcher, "a.rs"), None);
            assert_eq!(by_command(&mut watcher, "report.xml"), Some(true));
            assert_eq!(watcher.take()[0].1.files, ["a.rs", "report.xml"]);
            changed_in(&mut watcher, || {
                write(
                    &root,
                    "a.rs",
                    "by the command
",
                );
                std::fs::remove_file(root.join("b.rs")).expect("remove");
            });
            assert_eq!(by_command(&mut watcher, "a.rs"), Some(true));
            assert_eq!(by_command(&mut watcher, "b.rs"), Some(true));
            write(
                &root,
                "b.rs",
                "made again
",
            );
            assert_eq!(by_command(&mut watcher, "b.rs"), Some(false));
        }

        #[test]
        fn a_command_is_told_by_what_it_edits_creates_moves_and_deletes() {
            let (_dir, root) = repository(&[
                ("a.rs", "one\n"),
                ("b.rs", "two\n"),
                ("sub/c.rs", "three\n"),
                ("sub/d.rs", "four\n"),
            ]);
            let changes = changed(&root, || {
                write(&root, "a.rs", "ONE\n");
                write(&root, "new/e.rs", "five\n");
                std::fs::remove_file(root.join("b.rs")).expect("remove");
                std::fs::rename(root.join("sub/c.rs"), root.join("sub/moved.rs")).expect("move");
            });
            assert_eq!(
                changes.files,
                ["a.rs", "b.rs", "new/e.rs", "sub/c.rs", "sub/moved.rs"]
            );
            assert_eq!(changes.gap, None);
            assert_eq!(changed(&root, || {}), Changes::default());
        }

        #[test]
        fn ignored_paths_and_build_output_are_left_out() {
            let (_dir, root) = repository(&[
                (".gitignore", "*.log\n/out/\n!keep.log\n"),
                ("sub/.gitignore", "local.txt\n"),
                ("src/a.rs", "one\n"),
            ]);
            // Tracked in spite of the rule, so a project file.
            write(&root, "out/tracked.txt", "one\n");
            git(&root, &["add", "-f", "out/tracked.txt"]);
            let changes = changed(&root, || {
                write(&root, "run.log", "x");
                write(&root, "keep.log", "x");
                write(&root, "out/made.txt", "x");
                write(&root, "out/tracked.txt", "changed\n");
                write(&root, "sub/local.txt", "x");
                write(&root, "sub/other.txt", "x");
                // A build in a repository with no rule for its output.
                write(
                    &root,
                    "target/CACHEDIR.TAG",
                    "Signature: 8a477f597d28d172\n",
                );
                write(&root, "target/debug/app", "x");
                write(&root, "__pycache__/a.pyc", "x");
                write(&root, "node_modules/left/index.js", "x");
                write(&root, "src/a.rs", "two\n");
                // Another repository inside is one entry.
                write(&root, "vendor/lib/.git/HEAD", "x");
                write(&root, "vendor/lib/lib.rs", "x");
            });
            assert_eq!(
                changes.files,
                [
                    "keep.log",
                    "out/tracked.txt",
                    "src/a.rs",
                    "sub/other.txt",
                    "vendor/lib/"
                ]
            );
        }

        #[test]
        fn a_file_rewritten_as_it_was_did_not_change() {
            for version in ["2", "4"] {
                let (_dir, root) =
                    repository(&[("clean.rs", "one\n"), ("dirty.rs", "two\n"), ("x/y.rs", "")]);
                git(&root, &["update-index", "--index-version", version]);
                write(&root, "dirty.rs", "TWO\n");
                write(&root, "untracked.rs", "three\n");
                // An entry of its own form in the index.
                write(&root, "intended.rs", "four\n");
                git(&root, &["add", "-N", "intended.rs"]);
                let mut watcher = Watcher::new(Some(&root), is_test);
                let changes = changed_in(&mut watcher, || {
                    for (path, text) in [
                        ("clean.rs", "one\n"),
                        ("dirty.rs", "TWO\n"),
                        ("untracked.rs", "three\n"),
                        ("intended.rs", "four\n"),
                    ] {
                        std::fs::remove_file(root.join(path)).expect("remove");
                        write(&root, path, text);
                    }
                });
                assert_eq!(changes.files, [""; 0], "version {version}");
                // The same length with other content is a change.
                let changes = changed_in(&mut watcher, || {
                    write(&root, "clean.rs", "eno\n");
                    write(&root, "dirty.rs", "OWT\n");
                    write(&root, "untracked.rs", "eerht\n");
                });
                assert_eq!(
                    changes.files,
                    ["clean.rs", "dirty.rs", "untracked.rs"],
                    "version {version}"
                );
            }
        }

        #[test]
        fn a_file_with_other_line_ends_than_the_index_stores_is_still_known() {
            let (_dir, root) = repository(&[("b.txt", "one")]);
            write(&root, "a.txt", "one\r\ntwo\r\n");
            age(&root, "a.txt");
            git(&root, &["config", "core.autocrlf", "true"]);
            let add = std::process::Command::new("git")
                .args(["add", "a.txt"])
                .current_dir(&root)
                .output()
                .expect("git add");
            assert!(add.status.success(), "{add:?}");
            let changes = changed(&root, || write(&root, "a.txt", "one\r\ntwo\r\n"));
            assert_eq!(changes.files, [""; 0]);
        }

        #[test]
        fn only_test_files_that_lost_or_changed_a_line_are_rewritten() {
            let (_dir, root) = repository(&[
                ("src/a.py", "a\nb\n"),
                ("tests/added.py", "a\nb\n"),
                ("tests/changed.py", "a\nb\n"),
                ("tests/deleted.py", "a\n"),
            ]);
            // Changed since the commit, so only its text on disk is known.
            write(&root, "tests/dirty.py", "a\nb\n");
            let mut watcher = Watcher::new(Some(&root), is_test);
            let changes = changed_in(&mut watcher, || {
                write(&root, "src/a.py", "a\n");
                write(&root, "tests/added.py", "a\nnew\nb\nmore\n");
                write(&root, "tests/changed.py", "a\nB\n");
                write(&root, "tests/dirty.py", "b\n");
                write(&root, "tests/new.py", "x\n");
                std::fs::remove_file(root.join("tests/deleted.py")).expect("remove");
            });
            assert_eq!(changes.files.len(), 6, "{changes:?}");
            assert_eq!(
                changes.rewritten,
                ["tests/changed.py", "tests/deleted.py", "tests/dirty.py"]
            );
        }

        #[test]
        fn lines_of_a_test_are_missed_against_the_first_state_and_not_the_last() {
            let (_dir, root) = repository(&[("tests/a.py", "a\nb\n"), ("tests/b.py", "a\nb\n")]);
            let mut watcher = Watcher::new(Some(&root), is_test);
            let first = changed_in(&mut watcher, || {
                write(&root, "tests/a.py", "a\nb\nmine\n");
                write(&root, "tests/b.py", "b\n");
                write(&root, "tests/new.py", "x\n");
            });
            assert_eq!(first.rewritten, ["tests/b.py"]);
            // Its own lines, its own file, and a line put back.
            let second = changed_in(&mut watcher, || {
                write(&root, "tests/a.py", "a\nb\nbetter\n");
                write(&root, "tests/b.py", "a\nb\n\n");
                std::fs::remove_file(root.join("tests/new.py")).expect("remove");
            });
            assert_eq!(second.files.len(), 3, "{second:?}");
            assert_eq!(second.rewritten, [""; 0]);
            assert!(!watcher.still_lacks_lines("tests/a.py"));
            assert!(!watcher.still_lacks_lines("tests/b.py"));
            // An edit by a tool is told apart the same way.
            write(&root, "tests/a.py", "b\nbetter\n");
            watcher.touched(&[root.join("tests/a.py")]);
            assert!(watcher.still_lacks_lines("tests/a.py"));
            assert!(watcher.still_lacks_lines("tests/never-seen.py"));
        }

        #[test]
        fn a_change_between_two_commands_is_not_the_second_ones() {
            let (_dir, root) = repository(&[("a.rs", "one\n"), ("b.rs", "one\n")]);
            let mut tree = Tree::new(&root, is_test);
            tree.scan_first();
            write(&root, "a.rs", "by hand\n");
            // The command starts well after that edit.
            let later = SystemTime::now().checked_add(Duration::from_secs(60));
            assert_eq!(tree.compare(later, false).files, [""; 0]);
            // A background command may have been at work all along.
            write(&root, "b.rs", "by a watcher\n");
            assert_eq!(tree.compare(None, false).files, ["b.rs"]);
        }

        #[test]
        fn a_file_another_tool_changed_is_not_the_next_commands_change() {
            let (_dir, root) = repository(&[("a.rs", "one\n"), ("b.rs", "one\n")]);
            let mut watcher = Watcher::new(Some(&root), is_test);
            assert_eq!(changed_in(&mut watcher, || {}).files, [""; 0]);
            write(&root, "a.rs", "edited\n");
            std::fs::remove_file(root.join("b.rs")).expect("remove");
            watcher.touched(&[root.join("a.rs"), root.join("b.rs")]);
            assert_eq!(changed_in(&mut watcher, || {}).files, [""; 0]);
            let changes = changed_in(&mut watcher, || write(&root, "a.rs", "again\n"));
            assert_eq!(changes.files, ["a.rs"]);
        }

        #[test]
        fn a_scan_that_cannot_see_everything_says_so() {
            let (_dir, root) = directory();
            write(&root, "a.txt", "one\n");
            let changes = changed(&root, || {
                write(&root, "a.txt", "two\n");
                write(&root, ".cache/app/index", "x");
            });
            assert_eq!(changes.files, ["a.txt"]);
            assert_eq!(changes.gap, Some(Gap::NoRepository));

            let (_dir, root) = repository(&[("a.rs", "one\n"), ("b.rs", "one\n")]);
            let mut tree = Tree::new(&root, is_test);
            tree.max_files = 1;
            tree.scan_first();
            write(&root, "a.rs", "two\n");
            assert_eq!(tree.compare(None, false), cut_short());
            // The rest of the turn does not spend the same time again.
            tree.max_files = MAX_FILES;
            assert_eq!(tree.compare(None, false), cut_short());
            // Nor does the next turn, which starts with a watcher of its own.
            let edit = || write(&root, "a.rs", "three\n");
            assert_eq!(changed(&root, edit), cut_short());

            let missing = root.join("missing");
            assert_eq!(changed(&missing, || {}), cut_short());
            let mut nowhere = Watcher::new(None, is_test);
            assert_eq!(changed_in(&mut nowhere, || {}), cut_short());
        }
    }
}

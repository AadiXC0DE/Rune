//! A background index of workspace paths for `@` mentions and Tab completion.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::SortedSet;
use rune_term::fuzzy::{self, fold};
use rune_tools::workspace::Walker;

/// Files walked before the index stops.
pub const INDEX_CAP: usize = 50_000;
/// Age after which opening the menu rebuilds the index of a large project.
pub const REFRESH_AFTER: Duration = Duration::from_secs(30);
/// A walk that took no longer than this is made each time the menu opens.
const QUICK: Duration = Duration::from_millis(200);
/// So many paths are always few enough to be walked again. A busy machine makes the walk of
/// a small folder slow as well, and a file made there was missing for [`REFRESH_AFTER`].
const FEW: usize = 2_000;

/// Workspace-relative paths with `/` separators; directories end in `/`.
#[derive(Debug)]
pub struct FileIndex {
    paths: Arc<Vec<String>>,
    built: Instant,
    /// How long the walk took.
    took: Duration,
    /// The wall-clock start of the walk, to tell files made after it.
    started: std::time::SystemTime,
    truncated: bool,
}

impl FileIndex {
    /// Whether opening the menu walks the files again.
    fn is_stale(&self) -> bool {
        self.paths.len() <= FEW || self.took <= QUICK || self.built.elapsed() >= REFRESH_AFTER
    }

    fn build(root: &Utf8Path, named: &SortedSet<String>) -> Self {
        let built = Instant::now();
        let started = std::time::SystemTime::now();
        let Ok(walker) = Walker::new(root, INDEX_CAP) else {
            return Self {
                paths: Arc::new(Vec::new()),
                built,
                took: built.elapsed(),
                started,
                truncated: false,
            };
        };
        let mut walker = walker;
        let mut files = Vec::new();
        let mut directories = BTreeSet::new();
        for walked in walker.by_ref() {
            let Some(relative) = relative_form(&walked.relative) else {
                continue;
            };
            let mut end = 0;
            while let Some(slash) = relative.get(end..).and_then(|rest| rest.find('/')) {
                end = end.saturating_add(slash).saturating_add(1);
                if let Some(directory) = relative.get(..end) {
                    directories.insert(directory.to_owned());
                }
            }
            files.push(relative);
        }
        let truncated = walker.stopped();
        if truncated {
            let there = named.iter().filter(|path| root.join(path).is_file());
            files.extend(there.cloned());
        }
        let mut paths: Vec<String> = directories.into_iter().chain(files).collect();
        paths.sort_unstable();
        paths.dedup();
        Self {
            paths: Arc::new(paths),
            built,
            took: built.elapsed(),
            started,
            truncated,
        }
    }
}

/// A path is offered only when it can be typed back as one prompt token.
fn relative_form(path: &Utf8Path) -> Option<String> {
    let text = path.as_str().replace('\\', "/");
    (!text.is_empty() && !text.chars().any(char::is_control)).then_some(text)
}

/// The index shared between the prompt and the thread that builds it.
///
/// Only one build runs at a time; the previous index stays readable while a
/// rebuild runs, and nothing that asks for one waits. A default value was never
/// started and never builds.
#[derive(Clone, Debug, Default)]
pub struct SharedIndex(Arc<Mutex<State>>);

#[derive(Debug, Default)]
struct State {
    /// The folder to walk; none in an index that was never started.
    root: Option<Utf8PathBuf>,
    index: Option<FileIndex>,
    /// A thread is walking the folder.
    building: bool,
    /// A rebuild was asked for after that walk began, which may have missed
    /// what changed: it walks once more.
    again: bool,
    /// Something ran that may have changed files.
    changed: bool,
    /// Files that were worked on, to keep them where the walk stops early.
    named: SortedSet<String>,
}

impl SharedIndex {
    /// Spawns the first build.
    pub fn start(root: Utf8PathBuf) -> Self {
        let index = Self::default();
        index.state().root = Some(root);
        index.refresh(&SortedSet::new());
        index
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Rebuilds in the background when the index is older than [`REFRESH_AFTER`], or
    /// at any age where that is quick: another program may have made files.
    pub fn refresh_if_stale(&self, named: &SortedSet<String>) {
        let stale = self.state().index.as_ref().is_some_and(FileIndex::is_stale);
        if stale {
            self.refresh(named);
        }
    }

    /// Records that files may have changed.
    pub fn note_change(&self) {
        self.state().changed = true;
    }

    /// Rebuilds in the background when files may have changed since the last
    /// time this was asked.
    pub fn refresh_if_changed(&self, named: &SortedSet<String>) {
        if std::mem::take(&mut self.state().changed) {
            self.refresh(named);
        }
    }

    /// Rebuilds in the background and says whether a walk follows, which may
    /// be over by the time the caller looks. `named` are files that were
    /// worked on.
    pub fn refresh(&self, named: &SortedSet<String>) -> bool {
        let mut state = self.state();
        let Some(root) = state.root.clone() else {
            return false;
        };
        state.named.clone_from(named);
        if state.building {
            state.again = true;
            return true;
        }
        state.building = true;
        drop(state);
        let shared = self.clone();
        let spawned = std::thread::Builder::new()
            .name("rune-file-index".to_owned())
            .spawn(move || shared.build(&root));
        if spawned.is_err() {
            self.state().building = false;
            return false;
        }
        true
    }

    /// Walks the folder until nothing asked for another walk meanwhile.
    fn build(&self, root: &Utf8Path) {
        loop {
            let named = self.state().named.clone();
            let index = FileIndex::build(root, &named);
            let mut state = self.state();
            let before = state.index.replace(index);
            let again = std::mem::take(&mut state.again);
            state.building = again;
            drop(state);
            // Freeing a long list takes a while, so it is done without the lock.
            drop(before);
            if !again {
                return;
            }
        }
    }

    /// Whether a build is running.
    pub fn building(&self) -> bool {
        self.state().building
    }

    /// The paths of the last finished build and the wall-clock time its walk
    /// started, if any.
    pub fn snapshot_since(&self) -> Option<(Arc<Vec<String>>, std::time::SystemTime)> {
        self.state()
            .index
            .as_ref()
            .map(|index| (Arc::clone(&index.paths), index.started))
    }

    /// The paths of the last finished build, if any.
    pub fn snapshot(&self) -> Option<Arc<Vec<String>>> {
        self.snapshot_since().map(|(paths, _)| paths)
    }

    /// Whether the last finished build stopped at [`INDEX_CAP`].
    pub fn truncated(&self) -> bool {
        self.state()
            .index
            .as_ref()
            .is_some_and(|index| index.truncated)
    }

    /// An index that already holds these paths.
    #[cfg(test)]
    pub fn from_paths(paths: Vec<String>) -> Self {
        let index = Self::default();
        index.state().index = Some(FileIndex {
            paths: Arc::new(paths),
            built: Instant::now(),
            took: Duration::ZERO,
            started: std::time::SystemTime::now(),
            truncated: false,
        });
        index
    }

    #[cfg(test)]
    pub fn wait(&self) {
        while self.building() {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Ranks paths against a fuzzy query, best first.
pub fn rank(
    paths: &[String],
    query: &str,
    touched: &SortedSet<String>,
    limit: usize,
) -> Vec<String> {
    let query: Vec<char> = query.chars().map(fold).collect();
    let dotted = query.first() == Some(&'.');
    let mut original = Vec::new();
    let mut folded = Vec::new();
    let mut scored: Vec<(i64, &String)> = Vec::new();
    for path in paths {
        if !dotted && path.split('/').any(|segment| segment.starts_with('.')) {
            continue;
        }
        if !query.is_empty() && path.chars().map(fold).eq(query.iter().copied()) {
            continue;
        }
        original.clear();
        original.extend(path.chars());
        folded.clear();
        folded.extend(original.iter().copied().map(fold));
        let name = name_start(&original);
        let Some(mut score) = fuzzy::score(&original, &folded, &query, name) else {
            continue;
        };
        let prefix_of = |from: usize| {
            folded
                .get(from..)
                .is_some_and(|rest| rest.starts_with(&query))
        };
        if prefix_of(name) || (query.contains(&'/') && prefix_of(0)) {
            score = score.saturating_add(10);
        }
        if touched.contains(path) {
            score = score.saturating_add(8);
        }
        scored.push((score, path));
    }
    scored.sort_unstable_by(|(left_score, left), (right_score, right)| {
        right_score
            .cmp(left_score)
            .then_with(|| left.len().cmp(&right.len()))
            .then_with(|| left.as_bytes().cmp(right.as_bytes()))
    });
    scored
        .into_iter()
        .take(limit)
        .map(|(_, path)| path.clone())
        .collect()
}

/// Index of the first char of the last segment, ignoring a trailing `/`.
fn name_start(path: &[char]) -> usize {
    let end = if path.last() == Some(&'/') {
        path.len().saturating_sub(1)
    } else {
        path.len()
    };
    path.get(..end)
        .and_then(|head| head.iter().rposition(|&ch| ch == '/'))
        .map_or(0, |slash| slash.saturating_add(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_small_folder_is_walked_again_however_long_it_took() {
        let index = |paths: usize, took: Duration| FileIndex {
            paths: Arc::new(vec![String::new(); paths]),
            built: Instant::now(),
            took,
            started: std::time::SystemTime::now(),
            truncated: false,
        };
        let slow = Duration::from_secs(1);
        assert!(index(3, slow).is_stale());
        assert!(index(FEW + 1, Duration::ZERO).is_stale());
        assert!(!index(FEW + 1, slow).is_stale());
    }

    fn owned(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|&path| path.to_owned()).collect()
    }

    const FIXTURE: [&str; 12] = [
        "Cargo.toml",
        "README.md",
        "crates/",
        "crates/rune/",
        "crates/rune/src/main.rs",
        "crates/rune/src/session.rs",
        "docs/",
        "docs/guide.md",
        "scripts/remain.txt",
        "src/",
        "src/lib.rs",
        "src/main.rs",
    ];

    #[test]
    fn rank_orders_the_fixture_tree() {
        let paths = owned(&FIXTURE);
        let none = SortedSet::new();
        for (query, expected) in [
            (
                "srmain",
                &[
                    "src/main.rs",
                    "crates/rune/src/main.rs",
                    "scripts/remain.txt",
                ][..],
            ),
            (
                "main",
                &[
                    "src/main.rs",
                    "crates/rune/src/main.rs",
                    "scripts/remain.txt",
                ][..],
            ),
            ("guide", &["docs/guide.md"][..]),
            (
                "src/",
                &[
                    "src/lib.rs",
                    "src/main.rs",
                    "crates/rune/src/main.rs",
                    "crates/rune/src/session.rs",
                ][..],
            ),
            (
                "CT",
                &[
                    "Cargo.toml",
                    "crates/",
                    "crates/rune/",
                    "crates/rune/src/main.rs",
                ][..],
            ),
        ] {
            assert_eq!(rank(&paths, query, &none, 4), expected, "query {query}");
        }
    }

    #[test]
    fn hidden_paths_need_a_dot_query() {
        let paths = owned(&[".github/workflows/ci.yml", "src/cli.rs", ".gitignore"]);
        let none = SortedSet::new();
        assert_eq!(rank(&paths, "ci", &none, 10), ["src/cli.rs"]);
        assert_eq!(
            rank(&paths, ".git", &none, 10),
            [".gitignore", ".github/workflows/ci.yml"]
        );
    }

    #[test]
    fn touched_files_rank_higher() {
        let paths = owned(&["src/main.rs", "crates/rune/src/main.rs"]);
        let touched = SortedSet::from(["crates/rune/src/main.rs".to_owned()]);
        assert_eq!(
            rank(&paths, "main", &SortedSet::new(), 10),
            ["src/main.rs", "crates/rune/src/main.rs"]
        );
        assert_eq!(
            rank(&paths, "main", &touched, 10),
            ["crates/rune/src/main.rs", "src/main.rs"]
        );
    }

    #[test]
    fn empty_query_lists_touched_then_short_paths() {
        let paths = owned(&FIXTURE);
        let touched = SortedSet::from(["crates/rune/src/session.rs".to_owned()]);
        assert_eq!(
            rank(&paths, "", &touched, 5),
            [
                "crates/rune/src/session.rs",
                "src/",
                "docs/",
                "crates/",
                "README.md"
            ]
        );
    }

    #[test]
    fn an_ignored_file_is_not_indexed() {
        let temp = tempfile::tempdir().expect("fixture");
        let root = Utf8PathBuf::from_path_buf(temp.path().to_owned()).expect("UTF-8");
        std::fs::write(root.join(".gitignore"), "target/\nsecret.txt\n").expect("ignore");
        std::fs::create_dir_all(root.join("target")).expect("target");
        std::fs::write(root.join("target/x"), "built").expect("built");
        std::fs::write(root.join("secret.txt"), "secret").expect("secret");
        std::fs::create_dir_all(root.join("src")).expect("src");
        std::fs::write(root.join("src/main.rs"), "fn main() {}").expect("main");
        let index = SharedIndex::start(root);
        index.wait();
        let paths = index.snapshot().expect("built");
        assert_eq!(*paths, owned(&[".gitignore", "src/", "src/main.rs"]));
        assert!(!index.truncated());
    }

    #[test]
    fn the_index_stops_at_its_cap_and_says_so() {
        let temp = tempfile::tempdir().expect("fixture");
        let root = Utf8PathBuf::from_path_buf(temp.path().to_owned()).expect("UTF-8");
        for at in 0..=INDEX_CAP {
            std::fs::write(root.join(format!("f{at}")), "").expect("file");
        }
        let index = SharedIndex::start(root);
        index.wait();
        assert_eq!(index.snapshot().expect("built").len(), INDEX_CAP);
        assert!(index.truncated());
        // A file that was worked on is found wherever the walk stopped.
        let all = 0..=INDEX_CAP;
        let found = index.snapshot().expect("built");
        let missed = all
            .map(|at| format!("f{at}"))
            .find(|name| found.binary_search(name).is_err())
            .expect("a file the walk missed");
        index.refresh(&SortedSet::from([missed.clone(), "gone".to_owned()]));
        index.wait();
        let found = index.snapshot().expect("built");
        assert!(found.binary_search(&missed).is_ok());
        assert!(found.binary_search(&"gone".to_owned()).is_err());
    }

    #[test]
    fn a_new_file_is_found_once_something_may_have_changed() {
        let temp = tempfile::tempdir().expect("fixture");
        let root = Utf8PathBuf::from_path_buf(temp.path().to_owned()).expect("UTF-8");
        let index = SharedIndex::start(root.clone());
        index.wait();
        std::fs::write(root.join("later.txt"), "").expect("file");
        let none = SortedSet::new();
        index.refresh_if_changed(&none);
        index.wait();
        assert!(index.snapshot().expect("built").is_empty());
        index.note_change();
        index.refresh_if_changed(&none);
        index.wait();
        assert_eq!(*index.snapshot().expect("built"), ["later.txt"]);
        assert!(!index.state().changed);
    }

    #[test]
    fn a_change_during_a_build_is_walked_after_it_and_nobody_waits() {
        let temp = tempfile::tempdir().expect("fixture");
        let root = Utf8PathBuf::from_path_buf(temp.path().to_owned()).expect("UTF-8");
        let index = SharedIndex::from_paths(owned(&["old.txt"]));
        // A walk that has begun and has not come back yet.
        index.state().root = Some(root.clone());
        index.state().building = true;
        assert!(index.refresh(&SortedSet::new()));
        assert_eq!(*index.snapshot().expect("still readable"), ["old.txt"]);
        assert!(index.building() && index.state().again);
        std::fs::write(root.join("new.txt"), "").expect("file");
        index.build(&root);
        assert_eq!(*index.snapshot().expect("built"), ["new.txt"]);
        assert!(!index.building() && !index.state().again);
    }

    #[test]
    fn a_default_index_never_builds() {
        let index = SharedIndex::default();
        index.note_change();
        index.refresh_if_changed(&SortedSet::new());
        assert!(!index.refresh(&SortedSet::new()));
        index.wait();
        assert!(index.snapshot().is_none());
    }

    #[test]
    fn ranking_twenty_thousand_paths_is_fast() {
        let paths: Vec<String> = (0..20_000)
            .map(|at| format!("crates/module{}/src/file_{at}_handler.rs", at % 97))
            .collect();
        let touched = SortedSet::new();
        let started = Instant::now();
        let ranked = rank(&paths, "mod/hand", &touched, 50);
        let elapsed = started.elapsed();
        assert_eq!(ranked.len(), 50);
        let bound = if cfg!(debug_assertions) {
            Duration::from_millis(250)
        } else {
            Duration::from_millis(50)
        };
        assert!(elapsed < bound, "ranking took {elapsed:?}");
    }
}

//! Keeps what was typed and not sent on disk, so a session that ends in any way
//! gives it back next time in the same workspace.

use std::time::{Duration, Instant};

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::paths::Paths;
use sha2::{Digest, Sha256};

/// How long after one write the next may follow.
const WRITE_INTERVAL: Duration = Duration::from_secs(2);

/// The most that is written.
const MAX_DRAFT_BYTES: usize = 2 * 1024 * 1024;

/// Stands between two messages in the file. Nothing typed or pasted holds it.
const BETWEEN: char = '\u{1e}';

/// Most sessions of one workspace that keep a draft at the same time.
const PLACES: usize = 16;

/// Finds a place for what is typed in a session that opens in `workspace`, and what
/// one that is gone left unsent there, oldest first. It stays kept until the session
/// ends as it should, or it is sent.
///
/// Every open session has a place of its own, held by a lock that ends with its
/// process. So nobody takes the draft of a session that is still open.
#[must_use]
pub fn open(paths: &Paths, workspace: &Utf8Path) -> (Option<Autosave>, Vec<String>) {
    let first = path(paths, workspace);
    if let Some(folder) = first.parent() {
        let _ = rune_core::paths::create_missing_dir(folder);
    }
    let (mut place, mut left) = (None, Vec::new());
    for number in 1..=PLACES {
        let path = if number == 1 {
            first.clone()
        } else {
            let name = first.file_stem().unwrap_or_default();
            first.with_file_name(format!("{name}-{number}.txt"))
        };
        if place.is_some() && !path.exists() {
            continue;
        }
        let lock = rune_core::paths::try_lock_private(&path.with_extension("lock"));
        let Ok(Some(lock)) = lock else {
            continue;
        };
        if left.is_empty() {
            left = take(&path);
        }
        if place.is_none() {
            place = Some(Autosave {
                _lock: Some(lock),
                ..Autosave::new(path)
            });
        }
    }
    if let Some(place) = &mut place {
        place.before.clone_from(&left);
        place.flush(&[], "");
    }
    (place, left)
}

/// `<state root>/drafts/<first 16 hex digits of SHA-256 of the canonical
/// workspace>.txt`, so drafts of two workspaces never meet.
#[must_use]
fn path(paths: &Paths, workspace: &Utf8Path) -> Utf8PathBuf {
    let canonical = std::fs::canonicalize(workspace)
        .ok()
        .and_then(|path| Utf8PathBuf::from_path_buf(path).ok())
        .unwrap_or_else(|| workspace.to_path_buf());
    let digest = Sha256::digest(canonical.as_str().as_bytes());
    let name = digest.iter().take(8).fold(String::new(), |mut name, byte| {
        use std::fmt::Write as _;
        let _ = write!(name, "{byte:02x}");
        name
    });
    paths.state_root.join("drafts").join(format!("{name}.txt"))
}

/// Takes what a session left, removing the file.
fn take(path: &Utf8Path) -> Vec<String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let _ = std::fs::remove_file(path);
    text.split(BETWEEN)
        .filter(|message| !message.trim().is_empty())
        .map(str::to_owned)
        .collect()
}

/// Writes what is typed as it changes, at most every two seconds.
#[derive(Debug)]
pub struct Autosave {
    path: Utf8PathBuf,
    last_written: Option<Instant>,
    last_text: String,
    /// The messages of the last write that wait to be sent.
    waiting: Vec<String>,
    /// What an earlier session left, until it is sent or this one ends.
    before: Vec<String>,
    /// Keeps the place while the session is open.
    _lock: Option<std::fs::File>,
}

impl Autosave {
    /// Saves to `path`.
    #[must_use]
    const fn new(path: Utf8PathBuf) -> Self {
        Self {
            path,
            last_written: None,
            last_text: String::new(),
            waiting: Vec::new(),
            before: Vec::new(),
            _lock: None,
        }
    }

    /// The file for these messages, oldest first. One an earlier session left belongs to
    /// the prompt once it stands there: whoever changes or deletes it then means it.
    fn text_of(&mut self, waiting: &[&str], draft: &str) -> String {
        self.before.retain(|left| left != draft);
        let left = self.before.iter().map(String::as_str);
        let all: Vec<&str> = left
            .chain(waiting.iter().copied())
            .chain([draft])
            .filter(|message| !message.trim().is_empty())
            .collect();
        all.join(BETWEEN.encode_utf8(&mut [0; 4]))
    }

    /// Writes what is `waiting` to be sent, oldest first, and the `draft`, when they
    /// differ from what was written: the draft at most every two seconds, the rest at
    /// once. Returns how long until a draft that is not written yet may be.
    pub fn observe(&mut self, waiting: &[&str], draft: &str) -> Option<Duration> {
        self.observe_at(waiting, draft, Instant::now())
    }

    /// [`Self::observe`] at a given time, for a test's clock.
    pub fn observe_at(&mut self, waiting: &[&str], draft: &str, now: Instant) -> Option<Duration> {
        let text = self.text_of(waiting, draft);
        if text == self.last_text {
            return None;
        }
        let left = self.last_written.map_or(Duration::ZERO, |last| {
            WRITE_INTERVAL.saturating_sub(now.saturating_duration_since(last))
        });
        if *waiting == self.waiting && !left.is_zero() {
            return Some(left);
        }
        self.write(text, waiting, now);
        None
    }

    /// Writes the same now.
    pub fn flush(&mut self, waiting: &[&str], draft: &str) {
        let text = self.text_of(waiting, draft);
        if text != self.last_text {
            self.write(text, waiting, Instant::now());
        }
    }

    /// Keeps messages that were given back, until they are sent or the session ends.
    pub fn keep(&mut self, messages: &[String]) {
        for message in messages {
            if !self.before.contains(message) {
                self.before.push(message.clone());
            }
        }
    }

    /// Lets go of a message that was left or given back: it is sent now.
    pub fn sent(&mut self, message: &str) {
        self.before.retain(|left| left.trim() != message.trim());
    }

    /// Keeps only what this session leaves unsent as it ends.
    pub fn close(&mut self, waiting: &[&str], draft: &str) {
        self.before.clear();
        self.flush(waiting, draft);
    }

    fn write(&mut self, text: String, waiting: &[&str], now: Instant) {
        self.waiting = waiting.iter().map(|text| (*text).to_owned()).collect();
        self.last_written = Some(now);
        if text.is_empty() {
            let _ = std::fs::remove_file(&self.path);
        } else if text.len() <= MAX_DRAFT_BYTES {
            if let Some(parent) = self.path.parent() {
                let _ = rune_core::paths::create_missing_dir(parent);
            }
            let _ = rune_core::paths::write_private_atomic(&self.path, &text);
        }
        self.last_text = text;
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;

    fn fixture() -> (tempfile::TempDir, Utf8PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path =
            Utf8PathBuf::from_path_buf(dir.path().join("drafts").join("x.txt")).expect("utf8");
        (dir, path)
    }

    #[test]
    fn observe_writes_at_most_every_two_seconds() {
        let (_dir, path) = fixture();
        let mut autosave = Autosave::new(path.clone());
        let start = Instant::now();
        let read = || std::fs::read_to_string(&path).expect("the file");
        assert_eq!(autosave.observe_at(&[], "a", start), None);
        assert_eq!(read(), "a");
        let soon = start + Duration::from_millis(500);
        assert_eq!(
            autosave.observe_at(&[], "ab", soon),
            Some(Duration::from_millis(1_500))
        );
        assert_eq!(read(), "a");
        assert_eq!(
            autosave.observe_at(&[], "abc", start + Duration::from_secs(2)),
            None
        );
        assert_eq!(read(), "abc");
        assert_eq!(autosave.observe(&[], "abc"), None);
        assert!(autosave.observe(&[], "abcd").is_some());
        autosave.flush(&[], "abcd");
        assert_eq!(read(), "abcd");
    }

    #[test]
    fn an_empty_draft_removes_the_file() {
        let (_dir, path) = fixture();
        let mut autosave = Autosave::new(path.clone());
        autosave.flush(&[], "draft");
        assert!(path.exists());
        autosave.flush(&[""], " ");
        assert!(!path.exists());
        assert!(take(&path).is_empty());
        std::fs::write(&path, "left").expect("left");
        assert_eq!(take(&path), ["left"]);
        assert!(!path.exists());
    }

    #[test]
    fn what_was_left_stays_kept_beside_what_is_typed_until_it_is_sent() {
        let (_dir, path) = fixture();
        let mut autosave = Autosave::new(path.clone());
        autosave.before = vec!["one\ntwo".to_owned(), "three".to_owned()];
        autosave.flush(&["queued"], "typing");
        let mut again = Autosave::new(path.clone());
        again.before = take(&path);
        assert_eq!(again.before, ["one\ntwo", "three", "queued", "typing"]);
        // Brought back into the prompt it is there once, and sent it is gone.
        again.flush(&[], "three");
        assert_eq!(take(&path), ["one\ntwo", "queued", "typing", "three"]);
        // Deleted there it is gone too, and changed it is there as it is now.
        again.flush(&[], "");
        assert_eq!(take(&path), ["one\ntwo", "queued", "typing"]);
        again.flush(&[], "typing");
        again.flush(&[], "typing on");
        assert_eq!(take(&path), ["one\ntwo", "queued", "typing on"]);
        again.sent("queued ");
        again.flush(&[], "");
        assert_eq!(take(&path), ["one\ntwo"]);
        again.close(&["last"], "");
        assert_eq!(take(&path), ["last"]);
        again.close(&[], "");
        assert!(!path.exists());
    }

    /// What a closed session left. A process that another test starts just
    /// then can hold on to the lock for a moment.
    fn left_in(paths: &Paths, workspace: &Utf8Path) -> Vec<String> {
        let started = Instant::now();
        loop {
            let (place, left) = open(paths, workspace);
            if !left.is_empty() || started.elapsed() > Duration::from_secs(30) {
                if let Some(mut place) = place {
                    place.close(&[], "");
                }
                return left;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn an_open_session_keeps_its_draft_and_a_closed_one_leaves_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::resolve(None, None, None, None, dir.path().to_str());
        let work = Utf8Path::new("/work/one");
        let (first, left) = open(&paths, work);
        let mut first = first.expect("a place");
        assert!(left.is_empty());
        first.flush(&[], "the first draft");
        let (second, left) = open(&paths, work);
        let mut second = second.expect("a place of its own");
        assert!(left.is_empty(), "the first session is still open");
        second.flush(&[], "the second draft");
        assert!(open(&paths, work).1.is_empty());

        // Dropped without a clean exit, as when the process ends.
        drop(second);
        assert_eq!(left_in(&paths, work), ["the second draft"]);
        drop(first);
        assert_eq!(left_in(&paths, work), ["the first draft"]);
        assert!(open(&paths, work).1.is_empty(), "each comes back once");
    }

    #[test]
    fn what_was_left_and_not_taken_up_is_there_after_another_kill() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::resolve(None, None, None, None, dir.path().to_str());
        let work = Utf8Path::new("/work/two");
        std::fs::create_dir_all(paths.state_root.join("drafts")).expect("folder");
        std::fs::write(path(&paths, work), "old").expect("left");
        let (place, left) = open(&paths, work);
        assert_eq!(left, ["old"]);
        drop(place);
        assert_eq!(left_in(&paths, work), ["old"]);
    }

    #[test]
    fn drafts_of_two_workspaces_do_not_meet() {
        let paths = Paths::resolve(None, None, None, None, Some("/tmp/rune-draft-test"));
        let one = path(&paths, Utf8Path::new("/work/one"));
        let two = path(&paths, Utf8Path::new("/work/two"));
        assert_ne!(one, two);
        assert!(one.starts_with(paths.state_root.join("drafts")));
        assert_eq!(one.file_name().map(str::len), Some(16 + 4));
    }
}

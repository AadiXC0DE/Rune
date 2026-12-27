//! What the model knows of the files it changes, and which of them somebody else
//! changed meanwhile, so that a whole write takes nothing away unseen.

use std::collections::HashMap;

use rune_core::SortedSet;
use std::hash::{Hash as _, Hasher as _};
use std::time::{SystemTime, UNIX_EPOCH};

use camino::{Utf8Path, Utf8PathBuf};
use sha2::{Digest as _, Sha256};

/// Largest file that is read to tell whether it is still the same. A larger one is told
/// by its size and time.
const MAX_DIGESTED: u64 = 16 * 1024 * 1024;
/// Files remembered; past this, one is dropped to make room.
const MAX_FILES: usize = 1024;
/// Lines remembered of all files together, eight bytes each.
const MAX_LINES: usize = 1 << 20;
/// The bit of a line's fingerprint that says the model was shown it.
const SEEN: u64 = 1;

/// A file as it is on disk now.
pub(crate) struct Sight {
    /// Tells its content from any other.
    pub(crate) digest: [u8; 32],
    /// Its text, or its content when it is none; empty for a file told by its size and
    /// time.
    pub(crate) bytes: Vec<u8>,
    /// Whether it is told by its size and time.
    pub(crate) large: bool,
    /// When it was last changed or put in its place.
    arrived: SystemTime,
}

impl Sight {
    /// Looks at a file; `None` when it cannot be read or is no file.
    ///
    /// Opening a pipe waits for somebody who writes to it, and a device never ends.
    pub(crate) fn of(path: &Utf8Path) -> Option<Self> {
        let metadata = std::fs::metadata(path)
            .ok()
            .filter(std::fs::Metadata::is_file)?;
        let modified = metadata.modified().ok()?;
        #[cfg(unix)]
        let arrived = {
            use std::os::unix::fs::MetadataExt as _;
            use std::time::Duration;
            let seconds = u64::try_from(metadata.ctime()).unwrap_or_default();
            let rest = u64::try_from(metadata.ctime_nsec()).unwrap_or_default();
            let age = Duration::from_secs(seconds).checked_add(Duration::from_nanos(rest));
            age.and_then(|age| UNIX_EPOCH.checked_add(age))
        };
        #[cfg(not(unix))]
        let arrived = metadata.created().ok();
        let arrived = arrived.map_or(modified, |arrived| arrived.max(modified));
        if metadata.len() > MAX_DIGESTED {
            let age = modified.duration_since(UNIX_EPOCH).ok()?;
            let told = format!("{} {}", metadata.len(), age.as_nanos());
            return Some(Self {
                digest: Sha256::digest(told).into(),
                bytes: Vec::new(),
                large: true,
                arrived,
            });
        }
        let bytes = std::fs::read(path).ok()?;
        let digest = Sha256::digest(&bytes).into();
        // The model is shown the text of it, in whatever encoding it is.
        let decoded = match rune_core::encoding::decode(&bytes) {
            Some((std::borrow::Cow::Owned(text), _)) => Some(text.into_bytes()),
            _ => None,
        };
        let bytes = decoded.unwrap_or(bytes);
        Some(Self {
            digest,
            bytes,
            large: false,
            arrived,
        })
    }

    /// Its lines, without what ends them.
    pub(crate) fn lines(&self) -> impl Iterator<Item = &[u8]> {
        lines(&self.bytes)
    }
}

fn lines(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split_inclusive(|byte| *byte == b'\n')
        .map(|line| line.strip_suffix(b"\n").unwrap_or(line))
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
}

fn fingerprint(line: &[u8]) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    line.hash(&mut hasher);
    hasher.finish() & !SEEN
}

/// Whether names that differ in their case alone are those of one file.
pub(crate) const ONE_CASE: bool = cfg!(any(windows, target_os = "macos"));

/// Whether two paths are those of one file, as far as their letters tell.
fn is_same(one: &Utf8Path, other: &Utf8Path) -> bool {
    one == other || ONE_CASE && one.as_str().to_lowercase() == other.as_str().to_lowercase()
}

/// How a file differs from what the model knows of it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Difference {
    /// Whether somebody else changed it since the model last saw all of it.
    pub(crate) changed: bool,
    /// Lines there that it was not shown. A file too large to compare counts as one.
    pub(crate) unseen: usize,
    /// Lines it had been shown that are no longer there.
    pub(crate) gone: usize,
    /// Whether the same lines are in another order.
    pub(crate) moved: bool,
}

/// A file as the model knows it.
#[derive(Clone, Debug)]
struct View {
    digest: [u8; 32],
    /// The fingerprint of each line, with [`SEEN`] set in those it was shown. None
    /// for a file too large to compare.
    lines: Vec<u64>,
    difference: Difference,
}

/// How often each line is there: as one the model was shown, and as another.
fn counted(lines: impl Iterator<Item = u64>) -> HashMap<u64, [usize; 2]> {
    let mut counted: HashMap<u64, [usize; 2]> = HashMap::new();
    for line in lines {
        let [shown, not_shown] = counted.entry(line & !SEEN).or_default();
        let count = if line & SEEN == 0 { not_shown } else { shown };
        *count = count.saturating_add(1);
    }
    counted
}

/// What is remembered of a file.
#[derive(Clone, Debug)]
struct Known {
    path: Utf8PathBuf,
    /// The file as the model last saw it.
    view: Option<View>,
    /// What it held after a tool changed it, `None` for gone, and whether that was
    /// in this turn.
    left: Option<(Option<[u8; 32]>, bool)>,
    /// Whether somebody else changed it in this turn after a tool had.
    others: bool,
}

/// The files of a conversation as the model last saw them, and as this program
/// last left them. Kept in memory: a resumed session starts with none.
#[derive(Clone, Debug, Default)]
pub(crate) struct Views {
    /// The files, the one known longest first.
    files: Vec<Known>,
    /// Calls refused once, each with the file it would have replaced.
    refused: SortedSet<[u8; 32]>,
    /// When the turn began.
    since: Option<SystemTime>,
}

impl Views {
    /// Starts a turn, in which nothing has been changed yet.
    pub(crate) fn begin_turn(&mut self) {
        for known in &mut self.files {
            known.others = false;
            if let Some((_, now)) = &mut known.left {
                *now = false;
            }
        }
        self.since = Some(SystemTime::now());
    }

    fn known(&self, path: &Utf8Path) -> Option<&Known> {
        self.files.iter().find(|known| is_same(&known.path, path))
    }

    fn view(&self, path: &Utf8Path) -> Option<&View> {
        self.known(path)?.view.as_ref()
    }

    /// What is remembered of the file, from now on.
    fn remember(&mut self, path: &Utf8Path) -> &mut Known {
        let at = self.files.iter();
        let at = at.into_iter().position(|known| is_same(&known.path, path));
        let at = at.unwrap_or_else(|| {
            if self.files.len() >= MAX_FILES {
                self.files.remove(0);
            }
            self.files.push(Known {
                path: path.to_owned(),
                view: None,
                left: None,
                others: false,
            });
            self.files.len().saturating_sub(1)
        });
        &mut self.files[at]
    }

    /// The digest of a file as the model last saw it, if it has.
    pub(crate) fn digest(&self, path: &Utf8Path) -> Option<[u8; 32]> {
        self.view(path).map(|view| view.digest)
    }

    /// How the file differs from what the model knows, which is not at all when it
    /// knows every line of it. `None` for a file it has not seen.
    pub(crate) fn difference(&self, path: &Utf8Path) -> Option<Difference> {
        self.view(path).map(|view| view.difference)
    }

    /// Takes a file as it is now. Lines that are new to it count as shown when the
    /// change is `known`, as one the model made itself.
    pub(crate) fn follow(&mut self, path: &Utf8Path, now: &Sight, known: bool) {
        let earlier = self.remember(path).view.take();
        let mut difference = earlier
            .as_ref()
            .map_or_else(Difference::default, |view| view.difference);
        let changed = earlier
            .as_ref()
            .is_some_and(|view| view.digest != now.digest);
        let mut lines: Vec<u64> = now.lines().map(fingerprint).collect();
        let old = earlier.as_ref().map_or(&[][..], |view| &view.lines);
        let same = |(old, new): &(&u64, &mut u64)| **old & !SEEN == **new;
        let mut start = 0_usize;
        for (old, new) in old.iter().zip(&mut lines).take_while(same) {
            *new = *old;
            start = start.saturating_add(1);
        }
        let mut end = 0_usize;
        for (old, new) in old
            .get(start..)
            .unwrap_or_default()
            .iter()
            .rev()
            .zip(lines.get_mut(start..).unwrap_or_default().iter_mut().rev())
            .take_while(same)
        {
            *new = *old;
            end = end.saturating_add(1);
        }
        // Between them, a line is as it was before, wherever that was.
        let inner = start..old.len().saturating_sub(end);
        let mut before = counted(old.get(inner).unwrap_or_default().iter().copied());
        let mut arrived = false;
        let inner = start..lines.len().saturating_sub(end);
        let moved = !inner.is_empty();
        for line in lines.get_mut(inner).unwrap_or_default() {
            match before.get_mut(line) {
                Some([shown, _]) if *shown > 0 => {
                    *shown = shown.saturating_sub(1);
                    *line |= SEEN;
                }
                Some([_, not_shown]) if *not_shown > 0 => {
                    *not_shown = not_shown.saturating_sub(1);
                }
                _ if known => *line |= SEEN,
                _ => arrived = true,
            }
        }
        if !known {
            let gone: usize = before.values().map(|[shown, _]| shown).sum();
            difference.gone = difference.gone.saturating_add(gone);
            difference.changed |= changed;
            difference.moved |= changed && moved && !arrived && gone == 0;
        }
        difference.unseen = if now.large {
            // Nothing is known of one unless the model wrote it.
            let known = known || (earlier.is_some() && !changed && difference.unseen == 0);
            usize::from(!known)
        } else {
            lines.iter().filter(|line| **line & SEEN == 0).count()
        };
        let mut room = MAX_LINES.saturating_sub(lines.len());
        for known in self.files.iter_mut().rev() {
            let held = known.view.as_ref().map_or(0, |view| view.lines.len());
            if held > room {
                known.view = None;
            }
            room = room.saturating_sub(held);
        }
        self.remember(path).view = Some(View {
            digest: now.digest,
            lines,
            difference,
        });
    }

    /// Notes lines the model was shown, by their numbers, or that it knows the file.
    pub(crate) fn show(&mut self, path: &Utf8Path, numbers: Option<&[usize]>) {
        let mut known = self.files.iter_mut();
        let known = known.find(|known| is_same(&known.path, path));
        let Some(view) = known.and_then(|known| known.view.as_mut()) else {
            return;
        };
        for number in numbers.unwrap_or_default() {
            if let Some(line) = view.lines.get_mut(number.wrapping_sub(1))
                && *line & SEEN == 0
            {
                *line |= SEEN;
                view.difference.unseen = view.difference.unseen.saturating_sub(1);
            }
        }
        if numbers.is_none_or(|numbers| numbers.len() == view.lines.len()) {
            view.lines.iter_mut().for_each(|line| *line |= SEEN);
            view.difference = Difference::default();
        }
    }

    /// The numbers of the lines the model was not shown.
    pub(crate) fn unseen(&self, path: &Utf8Path) -> Vec<usize> {
        let lines = self.view(path).map_or(&[][..], |view| &view.lines);
        lines
            .iter()
            .zip(1..)
            .filter(|(line, _)| **line & SEEN == 0)
            .map(|(_, number)| number)
            .collect()
    }

    /// Whether `content` still has each line the model was not shown.
    pub(crate) fn keeps_unseen(&self, path: &Utf8Path, content: &str) -> bool {
        let kept = counted(lines(content.as_bytes()).map(fingerprint));
        self.view(path).is_some_and(|view| {
            !view.lines.is_empty()
                && view
                    .lines
                    .iter()
                    .all(|line| line & SEEN != 0 || kept.contains_key(line))
        })
    }

    /// Drops what is known of a file.
    pub(crate) fn forget(&mut self, path: &Utf8Path) {
        self.remember(path).view = None;
    }

    /// Notes a file a tool changed, as it is now, and drops what was known of one
    /// that is gone.
    pub(crate) fn leave(&mut self, path: &Utf8Path, now: Option<&Sight>) {
        if now.is_none() {
            self.forget(path);
        }
        self.remember(path).left = Some((now.map(|now| now.digest), true));
    }

    /// What a tool left a file as, if one changed it.
    pub(crate) fn left(&self, path: &Utf8Path) -> Option<[u8; 32]> {
        self.known(path)?.left?.0
    }

    /// Whether a tool of this turn changed the file.
    pub(crate) fn changed_now(&self, path: &Utf8Path) -> bool {
        self.known(path)
            .and_then(|known| known.left)
            .is_some_and(|(_, now)| now)
    }

    /// Whether the file may hold what somebody else wrote since a tool changed it or,
    /// where none did, since this turn began.
    pub(crate) fn may_be_others(&self, path: &Utf8Path, now: &Sight) -> bool {
        match self.known(path).and_then(|known| known.left) {
            Some((left, _)) => left != Some(now.digest),
            None => self.since.is_some_and(|since| now.arrived > since),
        }
    }

    /// Looks which files a tool of this turn changed are not as it left them. Asked
    /// before each command and at the end, so that what somebody saved in between is not
    /// taken for the work of a command. `by_command` says whether a file is as one left
    /// it, where that is known.
    pub(crate) fn note_others(&mut self, mut by_command: impl FnMut(&Utf8Path) -> Option<bool>) {
        for known in self.files.iter_mut().filter(|known| !known.others) {
            let Some((left, true)) = &mut known.left else {
                continue;
            };
            let now = Sight::of(&known.path).map(|now| now.digest);
            if now == *left {
                continue;
            }
            if by_command(&known.path) == Some(true) {
                *left = now;
            } else {
                known.others = true;
            }
        }
    }

    /// Takes the files a command names as it left them. Those git ignores and those
    /// outside the project are not compared, so its words are all that tells.
    pub(crate) fn leave_named(&mut self, command: &str, root: Option<&Utf8Path>) {
        let names: Vec<&str> = command
            .split(|letter: char| letter.is_whitespace() || "'\";|&<>()=,".contains(letter))
            .filter_map(|word| {
                word.trim_end_matches(['/', '\\'])
                    .rsplit(['/', '\\'])
                    .next()
            })
            .collect();
        let any = names.iter().any(|name| name.contains('*'));
        for known in self.files.iter_mut().filter(|known| !known.others) {
            let path = &known.path;
            let inside = root.and_then(|root| path.strip_prefix(root).ok());
            let mut parts = inside.unwrap_or(path).iter();
            let named = match inside {
                Some(_) => parts.any(|part| names.contains(&part)),
                None => parts.next_back().is_some_and(|part| names.contains(&part)),
            };
            if let Some((left, true)) = &mut known.left
                && (any || named)
            {
                *left = Sight::of(path).map(|now| now.digest);
            }
        }
    }

    /// The files a tool of this turn changed and somebody else after it.
    pub(crate) fn changed_after(&self) -> Vec<Utf8PathBuf> {
        let others = self.files.iter().filter(|known| {
            let now = || Sight::of(&known.path).map(|now| now.digest);
            // Back as the tool left it, or changed again by one, which keeps theirs first.
            known.others && known.left.is_none_or(|(left, _)| left != now())
        });
        others.map(|known| known.path.clone()).collect()
    }

    /// Moves what is known of a file along with it.
    pub(crate) fn rename(&mut self, from: &Utf8Path, to: &Utf8Path) {
        let view = self.remember(from).view.take();
        self.remember(to).view = view;
    }

    /// Notes a refused overwrite; false when the same one was refused before.
    pub(crate) fn refuse(&mut self, arguments: &str, digest: [u8; 32]) -> bool {
        let mut hasher = Sha256::new();
        hasher.update(digest);
        hasher.update(arguments.as_bytes());
        self.refused.insert(hasher.finalize().into())
    }
}

/// The numbers of the lines a `read_file` result shows whole.
pub(crate) fn shown_lines(result: &str, cut: bool) -> Vec<usize> {
    let mut shown = Vec::new();
    for line in result.lines() {
        if let Some((number, text)) = line.split_once('\t')
            && let Ok(number) = number.trim_start().parse()
            && !(text.ends_with(" bytes]") && text.contains(rune_tools::workspace::LINE_CUT))
        {
            shown.push(number);
        }
    }
    if cut {
        shown.pop();
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sight(text: &str) -> Sight {
        Sight {
            digest: Sha256::digest(text).into(),
            bytes: text.as_bytes().to_vec(),
            large: false,
            arrived: SystemTime::now(),
        }
    }

    #[test]
    fn lines_count_as_shown_only_when_they_were() {
        let path = Utf8Path::new("a.txt");
        let mut views = Views::default();
        let whole = sight("one\ntwo\nthree\nfour\n");
        views.follow(path, &whole, false);
        views.show(path, Some(&[1, 2, 9]));
        assert_eq!(views.unseen(path), [3, 4]);
        // Read page by page it is known.
        views.follow(path, &whole, false);
        views.show(path, Some(&[3, 4]));
        assert_eq!(views.difference(path), Some(Difference::default()));

        // Somebody adds a line and takes one away.
        let edited = sight("one\nNEW\ntwo\nfour\n");
        views.follow(path, &edited, false);
        let difference = Difference {
            changed: true,
            unseen: 1,
            gone: 1,
            moved: false,
        };
        assert_eq!(views.difference(path), Some(difference));
        assert_eq!(views.unseen(path), [2]);
        assert!(!views.keeps_unseen(path, "one\ntwo\n"));
        assert!(views.keeps_unseen(path, "NEW\r\nother\n"));
        // Another read of other lines does not make it known, nor does a change of
        // the model's own elsewhere.
        views.follow(path, &edited, false);
        views.show(path, Some(&[1]));
        views.follow(path, &sight("ONE\nNEW\ntwo\nFOUR\n"), true);
        assert_eq!(views.difference(path), Some(difference));
        assert_eq!(views.unseen(path), [2]);
        // A read of all of it does.
        views.show(path, Some(&[1, 2, 3, 4]));
        assert_eq!(views.difference(path), Some(Difference::default()));

        // Only what ends the lines changed, then only their order.
        views.follow(path, &sight("ONE\r\nNEW\r\ntwo\r\nFOUR\r\n"), false);
        assert!(!views.difference(path).expect("seen").moved);
        views.follow(path, &sight("NEW\nONE\ntwo\nFOUR\n"), false);
        assert!(views.difference(path).expect("seen").moved);
    }

    #[test]
    fn a_file_in_another_encoding_has_the_lines_it_is_shown_with() {
        let folder = tempfile::tempdir().expect("folder");
        let path = Utf8PathBuf::from_path_buf(folder.path().join("a.txt")).expect("utf8");
        let text = "\u{feff}one\r\nzwei\u{df}\r\n";
        let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        std::fs::write(&path, &bytes).expect("file");
        let now = Sight::of(&path).expect("sight");
        assert_eq!(now.lines().count(), 2);
        assert_eq!(now.digest, <[u8; 32]>::from(Sha256::digest(&bytes)));
        let mut views = Views::default();
        views.follow(&path, &now, false);
        views.show(&path, Some(&[1, 2]));
        assert_eq!(views.difference(&path), Some(Difference::default()));

        // What it holds after a tool changed it, and after somebody else did.
        views.begin_turn();
        views.leave(&path, Some(&now));
        views.note_others(|_| None);
        assert!(views.changed_after().is_empty());
        std::fs::write(&path, "theirs").expect("file");
        views.note_others(|_| None);
        assert_eq!(views.changed_after(), std::slice::from_ref(&path));
        views.begin_turn();
        assert!(views.changed_after().is_empty());
    }

    /// What a command did to a file is the turn's own, unless somebody had saved the file
    /// before that command began.
    #[test]
    fn a_file_a_command_changed_after_a_tool_is_not_somebody_elses() {
        let folder = tempfile::tempdir().expect("folder");
        let root = Utf8Path::from_path(folder.path()).expect("utf8");
        let path = root.join("logs/a.local");
        std::fs::create_dir(root.join("logs")).expect("folder");
        let write = |text: &str| std::fs::write(&path, text).expect("file");
        let mut views = Views::default();
        let left = |views: &mut Views, text: &str| {
            write(text);
            views.begin_turn();
            views.leave(&path, Sight::of(&path).as_ref());
        };
        for (command, theirs) in [
            ("sed -i s/a/b/ logs/a.local", false),
            ("rm -rf ./logs/", false),
            ("rm logs/*", false),
            ("python other.py", true),
        ] {
            left(&mut views, "tool");
            write("command");
            views.leave_named(command, Some(root));
            views.note_others(|_| None);
            assert_eq!(!views.changed_after().is_empty(), theirs, "{command}");
        }
        // Compared where git does not ignore it, and gone by a command.
        left(&mut views, "tool");
        std::fs::remove_file(&path).expect("removed");
        views.note_others(|_| Some(true));
        assert!(views.changed_after().is_empty());
        // Saved before the command began, whatever that did then.
        left(&mut views, "tool");
        write("mine");
        views.note_others(|_| None);
        write("command");
        views.leave_named("sed -i s/a/b/ logs/a.local", Some(root));
        views.note_others(|_| Some(true));
        assert_eq!(views.changed_after(), std::slice::from_ref(&path));
        // One a tool removed that somebody made again.
        views.begin_turn();
        views.leave(&path, None);
        views.note_others(|_| None);
        assert_eq!(views.changed_after(), std::slice::from_ref(&path));
    }

    #[test]
    fn a_read_shows_the_lines_it_has_whole() {
        let text = "a.txt: 9 lines, 90 bytes\n     1\tone\n     2\ttw... [line truncated, the line is 9000 bytes]\n     3\t4\tfive\n[end of file: 9 lines]\n";
        assert_eq!(shown_lines(text, false), [1, 3]);
        assert_eq!(shown_lines(text, true), [1]);
    }

    #[test]
    fn what_is_remembered_is_bounded() {
        let mut views = Views::default();
        let long = sight(&"x\n".repeat(MAX_LINES / 4));
        for name in ["a", "b", "c", "d", "e", "f"] {
            views.follow(Utf8Path::new(name), &long, true);
        }
        let held = views.files.iter().filter(|known| known.view.is_some());
        assert_eq!(held.count(), 4);
        assert!(views.difference(Utf8Path::new("f")).is_some());
    }
}

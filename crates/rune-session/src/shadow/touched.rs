//! Which files changed over several spans of a session, and what they held
//! before, for a review of what a session did.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use rune_core::SortedMap;
use rune_core::error::{ErrorCode, Result, RuneError};

use super::{DEFAULT_DEADLINE, Shadow, Stored, trimmed};

/// Trees named in one call, well within the longest command line of Windows.
pub(super) const TREES_AT_ONCE: usize = 200;

/// The mode git gives another repository inside the workspace.
const REPOSITORY: &str = "160000";

/// What a snapshot holds of a file, or its size where that is too much to read.
pub type HeldFile = std::result::Result<Vec<u8>, usize>;

/// A file as a snapshot has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// `100644`, `100755` for one that can be run, `120000` for a link or
    /// `160000` for another repository.
    pub mode: String,
    /// The object with its content, or the commit of another repository.
    pub object: String,
}

impl Entry {
    /// Whether it is a repository of its own, whose content nobody holds.
    #[must_use]
    pub fn is_repository(&self) -> bool {
        self.mode == REPOSITORY
    }

    /// Whether it is a link, whose content is where it leads.
    #[must_use]
    pub fn is_link(&self) -> bool {
        self.mode == "120000"
    }

    /// Whether it is a file that can be run.
    #[must_use]
    pub fn runs(&self) -> bool {
        self.mode == "100755"
    }
}

/// How a file was before a span and after it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Touched {
    /// The file, relative to the workspace, with `/` between its parts.
    pub path: String,
    /// Absent for one that was not there.
    pub before: Option<Entry>,
    /// Absent for one that is gone.
    pub after: Option<Entry>,
    /// Whether it was there before and too large for a snapshot.
    pub was_large: bool,
}

impl Shadow {
    /// The files that differ within each pair of trees or commits, in order and
    /// without private ones. Two gits answer for up to a hundred pairs, since a
    /// long session has many.
    ///
    /// A file too large for a snapshot is listed where it appears, and one that
    /// could not be read for one of the two is not.
    pub fn touched(&self, spans: &[(String, String)]) -> Result<Vec<Vec<Touched>>> {
        let mut found = Vec::with_capacity(spans.len());
        for spans in spans.chunks(TREES_AT_ONCE / 2) {
            let named = self.trees_of(spans.iter().flat_map(|(from, to)| [from, to]))?;
            let trees: Vec<&str> = named.lines().collect();
            self.compare_pairs(trees.as_chunks::<2>().0, &mut found)?;
        }
        Ok(found)
    }

    /// The ids of the trees that these trees and commits name, one on a line.
    pub(super) fn trees_of<'a>(&self, objects: impl Iterator<Item = &'a String>) -> Result<String> {
        let specs: Vec<String> = objects.map(|object| format!("{object}^{{tree}}")).collect();
        let mut arguments = vec!["rev-parse"];
        arguments.extend(specs.iter().map(String::as_str));
        Ok(trimmed(&self.git(&arguments, DEFAULT_DEADLINE)?))
    }

    fn compare_pairs(&self, pairs: &[[&str; 2]], found: &mut Vec<Vec<Touched>>) -> Result<()> {
        let heads: Vec<String> = pairs
            .iter()
            .map(|[from, to]| format!("{from} {to}\n"))
            .collect();
        let listed = self
            .snapshot_git_with(
                &[
                    "diff-tree",
                    "--stdin",
                    "-r",
                    "-z",
                    "--no-renames",
                    "--no-abbrev",
                ],
                None,
                Some(&|process| Ok(process.write(heads.concat().as_bytes(), DEFAULT_DEADLINE)?)),
                DEFAULT_DEADLINE,
            )
            .map_err(|failure| failure.error)?;
        let mut left_out: HashMap<&str, HashSet<String>> = HashMap::new();
        for tree in pairs.iter().flatten() {
            left_out.entry(*tree).or_insert_with(|| self.large_in(tree));
        }
        let private = self.private_files();
        // Each pair is repeated on a line, and its files follow, two fields each
        // with a zero byte after it.
        let mut rest = listed.as_slice();
        for ([from, to], head) in pairs.iter().zip(&heads) {
            rest = rest.strip_prefix(head.as_bytes()).ok_or_else(|| {
                RuneError::new(
                    ErrorCode::Internal,
                    "git compared other trees than it was asked to",
                )
            })?;
            let mut files = Vec::new();
            while rest.first() == Some(&b':') {
                let (Some(meta), Some(path)) = (field(&mut rest), field(&mut rest)) else {
                    break;
                };
                // `:<mode> <mode> <object> <object> <letter>`
                let meta: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
                let [mode, mode_after, object, object_after, _] = meta[..] else {
                    continue;
                };
                let entry = |mode: &str, object: &str| {
                    (mode != "000000").then(|| Entry {
                        mode: mode.to_owned(),
                        object: object.to_owned(),
                    })
                };
                files.push(Touched {
                    was_large: left_out[from].contains(&path),
                    before: entry(mode, object),
                    after: entry(mode_after, object_after),
                    path,
                });
            }
            let unread = self.unread_in(from, to);
            // An earlier version stored some files converted. What it changed that
            // way is no change.
            if self.is_converted(from) || self.is_converted(to) {
                let differ = self.diff(from, to)?;
                let differ: HashSet<&str> = differ.iter().map(|file| file.path.as_str()).collect();
                files.retain(|file| differ.contains(file.path.as_str()));
            }
            let mut appeared: Vec<&String> = left_out[to]
                .iter()
                .filter(|path| !left_out[from].contains(*path))
                .collect();
            appeared.sort_unstable();
            files.extend(appeared.into_iter().map(|path| Touched {
                path: path.clone(),
                before: None,
                after: None,
                was_large: false,
            }));
            files.retain(|file| {
                !private.holds(&self.workspace.join(&file.path))
                    && !unread.iter().any(|unread| {
                        file.path == unread.trim_end_matches('/')
                            || (unread.ends_with('/') && file.path.starts_with(unread))
                    })
            });
            found.push(files);
        }
        Ok(())
    }

    /// The content of these objects, each by its id. One of more than `largest`
    /// bytes is told by its size.
    pub fn contents(
        &self,
        objects: &[&str],
        largest: usize,
    ) -> Result<SortedMap<String, HeldFile>> {
        let mut found = SortedMap::new();
        if objects.is_empty() {
            return Ok(found);
        }
        let mut ids = String::new();
        for object in objects {
            let _ = writeln!(ids, "{object}");
        }
        let listed = self
            .snapshot_git_with(
                &["cat-file", "--batch-check=%(objectname) %(objectsize)"],
                None,
                Some(&|process| Ok(process.write(ids.as_bytes(), DEFAULT_DEADLINE)?)),
                DEFAULT_DEADLINE,
            )
            .map_err(|failure| failure.error)?;
        let listed = String::from_utf8_lossy(&listed);
        let mut wanted = Vec::new();
        for line in listed.lines() {
            // `<id> missing` for one the store does not have.
            let Some((object, size)) = line.split_once(' ') else {
                continue;
            };
            let Ok(size) = size.parse::<usize>() else {
                continue;
            };
            if size > largest {
                found.insert(object.to_owned(), Err(size));
            } else {
                let stored = Stored {
                    mode: "",
                    object,
                    size,
                };
                wanted.push((object, stored));
            }
        }
        self.read_files(wanted, &mut |object, _, content| {
            found.insert(object.to_owned(), Ok(content.to_vec()));
            Ok(())
        })?;
        Ok(found)
    }
}

/// Takes the text up to the next zero byte.
fn field(rest: &mut &[u8]) -> Option<String> {
    let end = rest.iter().position(|byte| *byte == 0)?;
    let (text, after) = rest.split_at(end);
    let text = String::from_utf8_lossy(text).into_owned();
    *rest = after.get(1..).unwrap_or_default();
    Some(text)
}

//! Taking back what a session changed and nothing else, file by file.
//!
//! A snapshot has the whole project, so putting one back would also take away what
//! the user did since. What a session changed is told by the snapshots around it.

use std::collections::{HashMap, HashSet};

use rune_core::error::Result;

use super::first::{IMPORT, push_blob};
use super::touched::{Entry, TREES_AT_ONCE, Touched};
use super::{FileChange, LARGE_FILE_BYTES, Shadow, WRITE_DEADLINE, blob_id, stored};

/// One change of a session to take back, or to bring back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    /// The tree or commit it left the files in; `None` for as they are now.
    pub from: Option<String>,
    /// The one its files go back to.
    pub to: String,
    /// The files somebody else changed in the midst of it.
    pub outside: Vec<Outside>,
    /// Whether what it changed cannot be told from what somebody else did.
    pub unsure: bool,
}

/// Files that changed outside a session while a turn of it ran.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outside {
    /// The snapshot that has them as they were left.
    pub tree: String,
    pub files: Vec<String>,
    /// Whether the turn had changed them before that.
    pub mixed: bool,
}

/// What taking steps back comes to.
#[derive(Debug)]
pub struct Back {
    /// The tree the files become.
    pub tree: String,
    /// The files both a step and somebody else changed, with what they did to them.
    pub both: Vec<FileChange>,
}

/// The folders a file of a tree is in, the nearest first.
fn folders_of(path: &str) -> impl Iterator<Item = &str> {
    path.rmatch_indices('/')
        .filter_map(|(at, _)| path.get(..at))
}

impl Shadow {
    /// `tree` with these files as they were before it was taken, `None` for one that
    /// was not there. One that no snapshot would take in is left out.
    pub fn with_originals(
        &self,
        tree: &str,
        files: &[(String, Option<Vec<u8>>)],
    ) -> Result<String> {
        let paths: Vec<String> = files.iter().map(|(path, _)| path.clone()).collect();
        let names: Vec<&str> = paths.iter().map(String::as_str).collect();
        if names.is_empty() {
            return Ok(tree.to_owned());
        }
        let listed = self.list(tree, &names)?;
        let ignored = self.ignored_by(tree, &paths)?;
        let mut blobs = Vec::new();
        let mut entries: Vec<(&str, Option<Entry>)> = Vec::new();
        for (path, content) in files {
            let held = stored(&listed).find(|(held, _)| held == path);
            let mode = held.map(|(_, stored)| stored.mode);
            let entry = match content {
                None => None,
                Some(content) => {
                    let left_out = content.len() as u64 > LARGE_FILE_BYTES
                        || ignored.contains(path)
                        || self.leaves_out(path);
                    if mode.is_none() && left_out {
                        continue;
                    }
                    push_blob(&mut blobs, content);
                    Some(Entry {
                        mode: mode.unwrap_or("100644").to_owned(),
                        object: blob_id(content),
                    })
                }
            };
            entries.push((path, entry));
        }
        if !blobs.is_empty() {
            self.snapshot_git_with(
                IMPORT,
                None,
                Some(&|process| Ok(process.write(&blobs, WRITE_DEADLINE)?)),
                WRITE_DEADLINE,
            )
            .map_err(|failure| failure.error)?;
        }
        let entries = entries
            .iter()
            .map(|(path, entry)| (*path, entry.as_ref()))
            .collect();
        self.with_files(tree, &entries)
    }

    /// `tree` with these paths, and what is below them, as `now` has it.
    pub fn leaving(&self, tree: &str, now: &str, paths: &[String]) -> Result<String> {
        if paths.is_empty() || tree == now {
            return Ok(tree.to_owned());
        }
        let below = |file: &str| {
            let below = |path: &String| file.strip_prefix(path.as_str());
            paths
                .iter()
                .filter_map(below)
                .any(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        let changed = self.touched(&[(now.to_owned(), tree.to_owned())])?;
        let left = changed.iter().flatten().filter(|file| below(&file.path));
        let left = left.map(|file| (file.path.as_str(), file.before.as_ref()));
        self.with_files(tree, &left.collect())
    }

    /// The tree that `now` becomes when `steps` are taken one after another.
    ///
    /// Only files a step changed are touched. One that somebody else changed after
    /// it goes back all the same and is named in [`Back::both`]. One they changed
    /// before a step touched it goes back to how they left it.
    pub fn step_back(&self, now: &str, steps: &[Step]) -> Result<Back> {
        let at = |object: &Option<String>| object.clone().unwrap_or_else(|| now.to_owned());
        let mut pairs: Vec<(String, String)> = Vec::new();
        for step in steps {
            pairs.push((at(&step.from), step.to.clone()));
            for outside in &step.outside {
                pairs.push((at(&step.from), outside.tree.clone()));
            }
        }
        let plain = steps
            .iter()
            .all(|step| step.outside.is_empty() && !step.unsure);
        let mut trees = Vec::new();
        for pairs in pairs.chunks(TREES_AT_ONCE / 2) {
            let named = self.trees_of(pairs.iter().flat_map(|(from, to)| [from, to]))?;
            let named: Vec<&str> = named.lines().collect();
            for [from, to] in named.as_chunks::<2>().0 {
                trees.push(((*from).to_owned(), (*to).to_owned()));
            }
        }
        // Nobody else changed anything, so the last snapshot is what it comes to.
        let mut reached = now;
        if plain
            && trees
                .iter()
                .all(|(from, to)| std::mem::replace(&mut reached, to) == from)
        {
            return Ok(Back {
                tree: reached.to_owned(),
                both: Vec::new(),
            });
        }
        // One an earlier version stored is read as a snapshot of today.
        let mut read = Vec::new();
        for (from, to) in trees {
            let as_now = |tree: String| -> Result<String> {
                Ok(if self.is_converted(&tree) {
                    self.read_as_now(&tree, now, true)?.into_owned()
                } else {
                    tree
                })
            };
            read.push((as_now(from)?, as_now(to)?));
        }
        let mut changes = self.touched(&read)?.into_iter().zip(&read).map(
            |(mut files, (_, to))| -> Vec<Touched> {
                // One left out of a snapshot for its size was not made after it.
                let large = self.large_in(to);
                files.retain(|file| file.before != file.after && !large.contains(&file.path));
                files
            },
        );
        let mut planned = Vec::new();
        for step in steps {
            let mut files = changes.next().unwrap_or_default();
            let mut mixed = Vec::new();
            for outside in &step.outside {
                let mut theirs = changes.next().unwrap_or_default();
                if outside.mixed {
                    mixed.extend(&outside.files);
                } else {
                    theirs.retain(|file| outside.files.contains(&file.path));
                    files.retain(|file| !outside.files.contains(&file.path));
                    files.append(&mut theirs);
                }
            }
            planned.push((files, mixed, step.unsure));
        }
        let paths: Vec<&str> = planned
            .iter()
            .flat_map(|(files, ..)| files.iter().map(|file| file.path.as_str()))
            .collect();
        if paths.is_empty() {
            return Ok(Back {
                tree: now.to_owned(),
                both: Vec::new(),
            });
        }
        // A file may stand now where a file that comes back needs a folder.
        let mut asked = paths.clone();
        for file in planned.iter().flat_map(|(files, ..)| files) {
            if file.after.is_some() {
                asked.extend(folders_of(&file.path).filter(|folder| {
                    std::fs::symlink_metadata(self.workspace.join(folder))
                        .is_ok_and(|meta| !meta.is_dir())
                }));
            }
        }
        let listed = self.list(now, &asked)?;
        let held: Vec<(&str, Entry)> = stored(&listed)
            .map(|(path, stored)| {
                let entry = Entry {
                    mode: stored.mode.to_owned(),
                    object: stored.object.to_owned(),
                };
                (path, entry)
            })
            .collect();
        let there: Vec<&str> = held.iter().map(|(path, _)| *path).collect();
        let held: HashMap<&str, Option<&Entry>> = held
            .iter()
            .map(|(path, entry)| (*path, Some(entry)))
            .collect();
        // Each file as it becomes, and those of both as the session had left them.
        let mut becomes: HashMap<&str, Option<&Entry>> = HashMap::new();
        let mut both: HashMap<&str, Option<&Entry>> = HashMap::new();
        for (files, mixed, unsure) in &planned {
            for file in files {
                let path = file.path.as_str();
                let is = becomes
                    .get(path)
                    .or_else(|| held.get(path))
                    .copied()
                    .flatten();
                if is == file.after.as_ref() {
                    continue;
                }
                let as_left = is == file.before.as_ref();
                if !as_left || *unsure || mixed.contains(&&file.path) {
                    let earlier = if as_left { &file.after } else { &file.before };
                    both.entry(path).or_insert(earlier.as_ref());
                }
                becomes.insert(path, file.after.as_ref());
            }
        }
        // What is in the way of a file and goes with no step is somebody else's: a file
        // where a folder has to be, or one in a folder where the file has to be.
        let back = || becomes.iter().filter(|(_, entry)| entry.is_some());
        let coming: HashSet<&str> = back().map(|(path, _)| *path).collect();
        let above: HashSet<&str> = back().flat_map(|(path, _)| folders_of(path)).collect();
        for path in there {
            let goes = matches!(becomes.get(path), Some(None));
            if !goes && (above.contains(path) || folders_of(path).any(|at| coming.contains(at))) {
                both.entry(path).or_insert(None);
            }
        }
        let tree = self.with_files(now, &becomes)?;
        let both = if both.is_empty() {
            Vec::new()
        } else {
            self.diff(&self.with_files(now, &both)?, now)?
        };
        Ok(Back { tree, both })
    }
}

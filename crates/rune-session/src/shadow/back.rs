//! Taking back what a session changed and nothing else, file by file.
//!
//! A snapshot has the whole project, so putting one back would also take away what
//! the user did since. What a session changed is told by the snapshots around it.

use std::collections::{BTreeMap, HashMap};

use rune_core::error::Result;

use super::first::{IMPORT, push_blob};
use super::touched::{Entry, TREES_AT_ONCE, Touched};
use super::{FileChange, LARGE_FILE_BYTES, Shadow, WRITE_DEADLINE, blob_id, stored};
use crate::event::OutsideChange;

/// One change of a session to take back, or to bring back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    /// The tree or commit it left the files in; `None` for as they are now.
    pub from: Option<String>,
    /// The one its files go back to.
    pub to: String,
    /// The files somebody else changed in the midst of it, each with the snapshot
    /// that has it as they left it.
    pub outside: Vec<(String, OutsideChange)>,
    /// Whether what it changed cannot be told from what somebody else did.
    pub unsure: bool,
}

/// What taking steps back comes to.
#[derive(Debug)]
pub struct Back {
    /// The tree the files become.
    pub tree: String,
    /// The files both a step and somebody else changed, with what they did to them.
    pub both: Vec<FileChange>,
}

impl Shadow {
    /// `tree` with these files as they were before it was taken, `None` for one that
    /// was not there. One that no snapshot would take in is left out.
    pub fn with_originals(
        &self,
        tree: &str,
        files: &BTreeMap<String, Option<Vec<u8>>>,
    ) -> Result<String> {
        let paths: Vec<String> = files.keys().cloned().collect();
        let names: Vec<&str> = paths.iter().map(String::as_str).collect();
        if names.is_empty() {
            return Ok(tree.to_owned());
        }
        let listed = self.list(tree, &names)?;
        let held: HashMap<&str, &str> = stored(&listed)
            .map(|(path, stored)| (path, stored.mode))
            .collect();
        let ignored = self.ignored_by(tree, &paths)?;
        let mut blobs = Vec::new();
        let mut entries = BTreeMap::new();
        for (path, content) in files {
            let mode = held.get(path.as_str()).copied();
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
            entries.insert(path.as_str(), entry);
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
            for (tree, _) in &step.outside {
                pairs.push((at(&step.from), tree.clone()));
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
            |(files, (_, to))| -> BTreeMap<String, Touched> {
                // One left out of a snapshot for its size was not made after it.
                let large = self.large_in(to);
                files
                    .into_iter()
                    .filter(|file| file.before != file.after && !large.contains(&file.path))
                    .map(|file| (file.path.clone(), file))
                    .collect()
            },
        );
        let mut planned = Vec::new();
        for step in steps {
            let mut files = changes.next().unwrap_or_default();
            let mut mixed = Vec::new();
            for (_, change) in &step.outside {
                let theirs = changes.next().unwrap_or_default().remove(&change.path);
                if change.mixed {
                    mixed.push(change.path.as_str());
                } else if let Some(theirs) = theirs {
                    files.insert(change.path.clone(), theirs);
                } else {
                    files.remove(&change.path);
                }
            }
            planned.push((files, mixed, step.unsure));
        }
        let paths: Vec<&str> = planned
            .iter()
            .flat_map(|(files, ..)| files.keys().map(String::as_str))
            .collect();
        if paths.is_empty() {
            return Ok(Back {
                tree: now.to_owned(),
                both: Vec::new(),
            });
        }
        let listed = self.list(now, &paths)?;
        let held: HashMap<&str, Entry> = stored(&listed)
            .map(|(path, stored)| {
                let entry = Entry {
                    mode: stored.mode.to_owned(),
                    object: stored.object.to_owned(),
                };
                (path, entry)
            })
            .collect();
        // Each file as it becomes, and those of both as the session had left them.
        let mut becomes: BTreeMap<&str, Option<&Entry>> = BTreeMap::new();
        let mut both: BTreeMap<&str, Option<&Entry>> = BTreeMap::new();
        for (files, mixed, unsure) in &planned {
            for (path, file) in files {
                let is = becomes
                    .get(path.as_str())
                    .copied()
                    .unwrap_or_else(|| held.get(path.as_str()));
                if is == file.after.as_ref() {
                    continue;
                }
                let as_left = is == file.before.as_ref();
                if !as_left || *unsure || mixed.contains(&path.as_str()) {
                    let earlier = if as_left { &file.after } else { &file.before };
                    both.entry(path).or_insert(earlier.as_ref());
                }
                becomes.insert(path, file.after.as_ref());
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

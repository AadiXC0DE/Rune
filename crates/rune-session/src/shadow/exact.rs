//! Files are stored as they are on disk, whatever the project says about how git
//! should store them.
//!
//! `.gitattributes` can make git keep a file with other line endings, in another
//! encoding or as a pointer. A restore writes what is stored, so the store's own
//! attributes, which win over the project's, turn all of that off.
//!
//! Stores of earlier versions did without them. Their snapshots stay as they are,
//! and are read here as a snapshot of today would hold the same files.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::error::Result;
use rune_core::paths;

use super::first::{ATTRIBUTES, IMPORT, push_blob, windows_lines};
use super::touched::Entry;
use super::{DEFAULT_DEADLINE, READ_AT_ONCE, Shadow, WRITE_DEADLINE, blob_id, trimmed};

/// Every conversion git knows, turned off. An encoding is only unset: git takes
/// `-working-tree-encoding` for the name of one, and fails.
const AS_THEY_ARE: &str = "* -text -filter -ident !working-tree-encoding\n";

/// Lists the snapshots taken before the store had those attributes, by commit
/// and tree.
const CONVERTED_FILE: &str = "rune-converted";

/// Lists the files that could not be read for a snapshot, each after its tree.
const UNREAD_FILE: &str = "rune-unread";

/// Lists the snapshots that left files out for their size, each tree with the
/// name of a list in the folder below.
const LARGE_FILE: &str = "rune-large";

/// Holds each such list once: they are the same for one snapshot after another.
const LARGE_LISTS: &str = "rune-large-lists";

/// One path of two trees, as each of them has it.
struct Pair {
    path: String,
    /// The mode and object in the tree that is read, all zeros where it has none.
    old: (String, String),
    /// The same in the tree it is compared with.
    now: (String, String),
}

impl Shadow {
    /// Turns the project's conversions off in this store.
    pub(super) fn keep_as_they_are(&self) -> Result<()> {
        let attributes = self.git_dir.join("info").join("attributes");
        paths::write_private(&attributes, AS_THEY_ARE)
    }

    /// Brings a store of an earlier version up to date, once, and returns the files
    /// whose content it does not hold yet.
    pub(super) fn upgrade(&self) -> Result<Vec<String>> {
        if self.git_dir.join("info").join("attributes").exists() {
            return Ok(Vec::new());
        }
        let snapshots = self.git(
            &["log", "--glob=refs/rune/*", "--format=%H%n%T"],
            DEFAULT_DEADLINE,
        )?;
        let snapshots = String::from_utf8_lossy(&snapshots);
        paths::write_private(&self.git_dir.join(CONVERTED_FILE), &snapshots)?;
        let again = self.renew().unwrap_or_else(|| {
            let _ = std::fs::remove_file(&self.index);
            Vec::new()
        });
        self.keep_as_they_are()?;
        Ok(again)
    }

    /// Notes what a new snapshot holds: every file as it is, but for `unread`.
    pub(super) fn note_tree(&self, tree: &str, unread: &[String]) -> Result<()> {
        // An unchanged project can have the tree an earlier version stored.
        let converted = self.lines_of(CONVERTED_FILE);
        if converted.lines().any(|line| line == tree) {
            let rest: String = converted
                .split_inclusive('\n')
                .filter(|line| line.trim_end() != tree)
                .collect();
            paths::write_private(&self.git_dir.join(CONVERTED_FILE), &rest)?;
        }
        if unread.is_empty() {
            return Ok(());
        }
        let mut noted = self.lines_of(UNREAD_FILE);
        for path in unread {
            let line = format!("{tree}\t{path}");
            if !noted.lines().any(|noted| noted == line) {
                let _ = writeln!(noted, "{line}");
            }
        }
        paths::write_private(&self.git_dir.join(UNREAD_FILE), &noted)
    }

    /// Notes which files a new snapshot leaves out for their size. One that is
    /// small later was not made by the turn that made it small.
    pub(super) fn note_large(&self, tree: &str, large: &[String]) -> Result<()> {
        if large.is_empty() {
            return Ok(());
        }
        let list = large.join("\0");
        let name = blob_id(list.as_bytes());
        let line = format!("{tree} {name}");
        let mut noted = self.lines_of(LARGE_FILE);
        if noted.lines().any(|noted| noted == line) {
            return Ok(());
        }
        let folder = self.git_dir.join(LARGE_LISTS);
        paths::create_dir_private(&folder)?;
        paths::write_private(&folder.join(name), &list)?;
        let _ = writeln!(noted, "{line}");
        paths::write_private(&self.git_dir.join(LARGE_FILE), &noted)
    }

    /// The files left out of `tree` for their size.
    pub(super) fn large_in(&self, tree: &str) -> HashSet<String> {
        self.lines_of(LARGE_FILE)
            .lines()
            .filter_map(|line| line.split_once(' '))
            .filter(|(of, _)| *of == tree)
            .map(|(_, list)| self.lines_of(&format!("{LARGE_LISTS}/{list}")))
            .flat_map(|list| list.split('\0').map(str::to_owned).collect::<Vec<_>>())
            .collect()
    }

    /// The files that could not be read for one of two trees. A folder is another
    /// repository, and ends with a slash.
    pub(super) fn unread_in(&self, tree: &str, other: &str) -> Vec<String> {
        self.lines_of(UNREAD_FILE)
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .filter(|(of, _)| *of == tree || *of == other)
            .map(|(_, path)| path.to_owned())
            .collect()
    }

    /// Whether an earlier version stored `tree`, with files converted.
    pub(super) fn is_converted(&self, tree: &str) -> bool {
        self.lines_of(CONVERTED_FILE)
            .lines()
            .any(|line| line == tree)
    }

    fn lines_of(&self, file: &str) -> String {
        std::fs::read_to_string(self.git_dir.join(file)).unwrap_or_default()
    }

    /// `tree` as a snapshot of today would hold its files, to compare with `now`
    /// and to write to the project.
    ///
    /// A file one of the two could not read is as `now` has it, so it is neither
    /// shown as changed nor written over with what an earlier look found.
    ///
    /// So is a file that `tree` left out for its size, when `tree` is the `earlier`
    /// one: the later one did not get it from the turn between them. The other way
    /// round it counts as gone, since one that a snapshot holds stays in the next
    /// ones however large it grows.
    pub(super) fn read_as_now<'a>(
        &self,
        tree: &'a str,
        now: &str,
        earlier: bool,
    ) -> Result<Cow<'a, str>> {
        let converted = self.lines_of(CONVERTED_FILE);
        let is_converted = |tree: &str| converted.lines().any(|line| line == tree);
        let converted = is_converted(tree) && !is_converted(now);
        let noted = self.lines_of(UNREAD_FILE);
        let unread: Vec<&str> = noted
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .filter(|(of, _)| *of == tree || *of == now)
            .map(|(_, path)| path)
            .collect();
        let large = if earlier {
            self.large_in(tree)
        } else {
            HashSet::new()
        };
        if !converted && unread.is_empty() && large.is_empty() {
            return Ok(Cow::Borrowed(tree));
        }
        let (left, pairs): (Vec<Pair>, Vec<Pair>) =
            self.pairs(tree, now)?.into_iter().partition(|pair| {
                large.contains(&pair.path)
                    || unread.iter().any(|unread| {
                        // Another repository is a folder, listed with a slash.
                        pair.path == unread.trim_end_matches('/')
                            || (unread.ends_with('/') && pair.path.starts_with(unread))
                    })
            });
        let mut entries: Vec<Change> = left.into_iter().map(|pair| (pair.path, pair.now)).collect();
        let scratch = Scratch::new(self)?;
        scratch.shadow.git(&["read-tree", tree], DEFAULT_DEADLINE)?;
        if converted {
            entries.extend(self.unconverted(tree, &pairs, &scratch)?);
        }
        if entries.is_empty() {
            return Ok(Cow::Borrowed(tree));
        }
        scratch.tree_of(&entries).map(Cow::Owned)
    }

    /// `tree` with these files as given, `None` for one it is not to have.
    pub(super) fn with_files(
        &self,
        tree: &str,
        files: &BTreeMap<&str, Option<&Entry>>,
    ) -> Result<String> {
        if files.is_empty() {
            return Ok(tree.to_owned());
        }
        let scratch = Scratch::new(self)?;
        scratch.shadow.git(&["read-tree", tree], DEFAULT_DEADLINE)?;
        let entries: Vec<Change> = files
            .iter()
            .map(|(path, entry)| {
                let gone = || ("000000".to_owned(), "0".repeat(40));
                let is = |entry: &&Entry| (entry.mode.clone(), entry.object.clone());
                ((*path).to_owned(), entry.as_ref().map_or_else(gone, is))
            })
            .collect();
        scratch.tree_of(&entries)
    }

    /// The paths two trees differ in.
    fn pairs(&self, tree: &str, now: &str) -> Result<Vec<Pair>> {
        let listed = self.git(
            &[
                "diff-tree",
                "-r",
                "-z",
                "--no-renames",
                "--no-abbrev",
                tree,
                now,
            ],
            DEFAULT_DEADLINE,
        )?;
        let listed = String::from_utf8_lossy(&listed);
        let mut fields = listed.split('\0');
        let mut pairs = Vec::new();
        while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
            // `:<mode> <mode> <object> <object> <letter>`
            let meta: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
            if let [mode, mode_now, object, object_now, _] = meta[..] {
                pairs.push(Pair {
                    path: path.to_owned(),
                    old: (mode.to_owned(), object.to_owned()),
                    now: (mode_now.to_owned(), object_now.to_owned()),
                });
            }
        }
        Ok(pairs)
    }

    /// What the files of a converted snapshot were before git converted them, for
    /// those that were not as they are stored.
    ///
    /// The file as it is now tells its line endings. Where that says nothing, git
    /// converts back as it does on a checkout.
    fn unconverted(&self, tree: &str, pairs: &[Pair], scratch: &Scratch) -> Result<Vec<Change>> {
        let names = self.git(
            &["ls-tree", "-r", "-z", "--name-only", "--full-tree", tree],
            DEFAULT_DEADLINE,
        )?;
        let has_attributes = names
            .split(|byte| *byte == 0)
            .any(|name| name.ends_with(ATTRIBUTES.as_bytes()));
        let files: Vec<&Pair> = pairs
            .iter()
            .filter(|pair| pair.old.0.starts_with("100"))
            .filter(|pair| pair.now.0.starts_with("100") || is_none(&pair.now.1))
            .collect();
        if !has_attributes || files.is_empty() {
            return Ok(Vec::new());
        }
        let mut entries = Vec::new();
        let mut blobs = Vec::new();
        let mut by_git = Vec::new();
        self.each_content(&files, &mut |pair, old, now| {
            let keyword = |content: &[u8]| content.windows(4).any(|part| part == b"$Id$");
            if is_none(&pair.now.1)
                || (is_text(old) && !is_text(now))
                || (keyword(old) && !keyword(now))
            {
                by_git.push((pair, now.to_vec()));
                return;
            }
            let windows = windows_lines(old);
            let object = if unix_lines(now) == old {
                pair.now.1.clone()
            } else if windows != old && now.contains(&b'\n') && windows_lines(now) == now {
                push_blob(&mut blobs, &windows);
                blob_id(&windows)
            } else {
                return;
            };
            entries.push((pair.path.clone(), (pair.old.0.clone(), object)));
        })?;
        scratch.convert_back(self, tree, &by_git, &mut blobs, &mut entries)?;
        if !blobs.is_empty() {
            self.snapshot_git_with(
                IMPORT,
                None,
                Some(&|process| Ok(process.write(&blobs, WRITE_DEADLINE)?)),
                WRITE_DEADLINE,
            )?;
        }
        Ok(entries)
    }

    /// Hands both contents of each pair to `each`, the second empty where there is
    /// none. A pair too large to hold is passed over.
    fn each_content<'a>(&self, pairs: &[&'a Pair], each: &mut Each<'a, '_>) -> Result<()> {
        let ids = |pairs: &[&Pair]| -> Vec<u8> {
            let both = pairs.iter().flat_map(|pair| [&pair.old.1, &pair.now.1]);
            both.filter(|object| !is_none(object))
                .flat_map(|object| [object.as_bytes(), b"\n"].concat())
                .collect()
        };
        let asked = ids(pairs);
        let sizes = self.snapshot_git_with(
            &["cat-file", "--batch-check=%(objectsize)"],
            None,
            Some(&|process| Ok(process.write(&asked, DEFAULT_DEADLINE)?)),
            DEFAULT_DEADLINE,
        )?;
        let sizes = String::from_utf8_lossy(&sizes);
        let mut sizes = sizes
            .lines()
            .map(|size| size.parse().unwrap_or(READ_AT_ONCE));
        let mut batch: Vec<&'a Pair> = Vec::new();
        let mut bytes = 0_usize;
        for pair in pairs {
            let mut size: usize = sizes.next().unwrap_or(READ_AT_ONCE);
            if !is_none(&pair.now.1) {
                size = size.saturating_add(sizes.next().unwrap_or(READ_AT_ONCE));
            }
            if size >= READ_AT_ONCE {
                continue;
            }
            if bytes.saturating_add(size) > READ_AT_ONCE {
                self.each_of_batch(&batch, &ids(&batch), each)?;
                batch.clear();
                bytes = 0;
            }
            batch.push(pair);
            bytes = bytes.saturating_add(size);
        }
        self.each_of_batch(&batch, &ids(&batch), each)
    }

    fn each_of_batch<'a>(
        &self,
        pairs: &[&'a Pair],
        ids: &[u8],
        each: &mut Each<'a, '_>,
    ) -> Result<()> {
        if pairs.is_empty() {
            return Ok(());
        }
        let held = self.snapshot_git_with(
            &["cat-file", "--batch"],
            None,
            Some(&|process| Ok(process.write(ids, DEFAULT_DEADLINE)?)),
            WRITE_DEADLINE,
        )?;
        let mut rest = held.as_slice();
        for pair in pairs {
            let Some(old) = next_object(&mut rest) else {
                break;
            };
            let now = if is_none(&pair.now.1) {
                Some(&[][..])
            } else {
                next_object(&mut rest)
            };
            let Some(now) = now else {
                break;
            };
            each(pair, old, now);
        }
        Ok(())
    }
}

/// Takes the next object off what `cat-file --batch` printed: `<id> blob <size>`,
/// a line break, the content and another one.
fn next_object<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
    let end = rest.iter().position(|byte| *byte == b'\n')?;
    let head = std::str::from_utf8(rest.get(..end)?).ok()?;
    let size: usize = head.rsplit(' ').next()?.parse().ok()?;
    let start = end.checked_add(1)?;
    let stop = start.checked_add(size)?;
    let content = rest.get(start..stop)?;
    *rest = rest.get(stop.checked_add(1)?..)?;
    Some(content)
}

/// The content with every line ending written as Unix does.
fn unix_lines(content: &[u8]) -> Vec<u8> {
    let mut file = Vec::with_capacity(content.len());
    for line in content.split_inclusive(|byte| *byte == b'\n') {
        match line.strip_suffix(b"\r\n") {
            Some(text) => {
                file.extend_from_slice(text);
                file.push(b'\n');
            }
            None => file.extend_from_slice(line),
        }
    }
    file
}

/// Whether an object id stands for nothing.
fn is_none(object: &str) -> bool {
    object.bytes().all(|byte| byte == b'0')
}

/// Whether a file is text in the encoding git stores text in.
fn is_text(content: &[u8]) -> bool {
    !content.contains(&0) && std::str::from_utf8(content).is_ok()
}

/// Is given a pair and both its contents.
type Each<'a, 'b> = dyn FnMut(&'a Pair, &[u8], &[u8]) + 'b;

/// What a path of a tree is to become.
type Change = (String, (String, String));

/// A folder of the store for reading one older snapshot, removed with this.
struct Scratch {
    folder: Utf8PathBuf,
    /// The store, with an index of its own.
    shadow: Shadow,
    /// A git directory without the attributes that turn conversions off, on that
    /// index and with a work tree in the folder.
    converting: Shadow,
}

impl Scratch {
    /// The tree its index holds once these files are as given.
    fn tree_of(&self, entries: &[Change]) -> Result<String> {
        let mut listed = Vec::new();
        for (path, (mode, object)) in entries {
            listed.extend_from_slice(format!("{mode} {object}\t{path}\0").as_bytes());
        }
        self.shadow.snapshot_git_with(
            &["update-index", "-z", "--replace", "--index-info"],
            None,
            Some(&|process| Ok(process.write(&listed, DEFAULT_DEADLINE)?)),
            DEFAULT_DEADLINE,
        )?;
        let tree = self.shadow.git(&["write-tree"], DEFAULT_DEADLINE)?;
        Ok(trimmed(&tree))
    }

    fn new(store: &Shadow) -> Result<Self> {
        let folder = store
            .git_dir
            .join(format!("rune-older-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let index = folder.join("index");
        let with = |git_dir: &Utf8Path, work_tree: &Utf8Path| Shadow {
            git_dir: git_dir.to_owned(),
            work_tree: work_tree.to_owned(),
            index: index.clone(),
            workspace: store.workspace.clone(),
            exclude: store.exclude.clone(),
            sessions: store.sessions.clone(),
        };
        let files = folder.join("files");
        let scratch = Self {
            shadow: with(&store.git_dir, &store.work_tree),
            converting: with(&folder, &files),
            folder,
        };
        // As little as git takes for a repository.
        for folder in [
            &scratch.folder,
            &files,
            &scratch.folder.join("objects"),
            &scratch.folder.join("refs"),
        ] {
            paths::create_dir_private(folder)?;
        }
        paths::write_private(&scratch.folder.join("HEAD"), "ref: refs/heads/none\n")?;
        Ok(scratch)
    }

    /// Lets git convert files of `tree` back as it does on a checkout. A file that
    /// git would store the way the tree has it is one that did not change.
    fn convert_back(
        &self,
        store: &Shadow,
        tree: &str,
        files: &[(&Pair, Vec<u8>)],
        blobs: &mut Vec<u8>,
        entries: &mut Vec<Change>,
    ) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let objects = store.git_dir.join("objects");
        let names: Vec<u8> = files
            .iter()
            .flat_map(|(pair, _)| [pair.path.as_bytes(), b"\0"].concat())
            .collect();
        let git = |args: &[&str]| {
            self.converting.snapshot_git_with(
                args,
                Some(&objects),
                Some(&|process| Ok(process.write(&names, DEFAULT_DEADLINE)?)),
                WRITE_DEADLINE,
            )
        };
        // One that cannot be written here is left as the tree has it.
        let _ = git(&["checkout-index", "-z", "--stdin"]);
        let mut converted = Vec::with_capacity(files.len());
        for (pair, now) in files {
            let file = self.converting.work_tree.join(&pair.path);
            converted.push(std::fs::read(&file).ok());
            if !is_none(&pair.now.1) && file.exists() {
                std::fs::write(&file, now)?;
            }
        }
        let _ = git(&["update-index", "-z", "--stdin"]);
        let changed = git(&["diff-index", "--cached", "-z", "--name-only", tree])?;
        let changed: Vec<&[u8]> = changed.split(|byte| *byte == 0).collect();
        for ((pair, _), converted) in files.iter().zip(converted) {
            let Some(converted) = converted else {
                continue;
            };
            let object = if is_none(&pair.now.1) || changed.contains(&pair.path.as_bytes()) {
                push_blob(blobs, &converted);
                blob_id(&converted)
            } else {
                pair.now.1.clone()
            };
            entries.push((pair.path.clone(), (pair.old.0.clone(), object)));
        }
        Ok(())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

#[cfg(test)]
mod tests;

//! The first snapshot of a project, which would otherwise read and store every
//! file of it one at a time.
//!
//! What git already tracks is taken over from the project's own repository: its
//! index says which files are as they were stored, and what they hold is copied
//! into the store as one pack. The repository is only read, and from then on the
//! store does without it, so nothing done to it afterwards, its garbage
//! collection included, can take a checkpoint apart.
//!
//! Until git packs a repository it holds every object in a file of its own, and
//! opens one after another. Several gits, each asked for a part, read many times
//! as fast. The project's files say the same, but opening those for the first time
//! has each of them scanned on Windows, which takes longer than all the rest.
//!
//! What git does not track is read by several threads and stored in one pack.
//! A file of its own for each object is what takes the time on Windows, where
//! every new file is scanned as it is closed.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

use camino::Utf8Path;
use rune_core::error::Result;
use rune_core::git_index::{self, Entry, Repository};
use rune_core::paths;
use rune_exec::session::Process;
use sha2::Digest as _;

use super::{
    DEFAULT_DEADLINE, LARGE_FILE_BYTES, Shadow, WRITE_DEADLINE, environment, for_git, run_git_named,
};

/// Fewest files for which this is worth more than it costs.
const MANY: usize = 100;

/// Most threads that read files.
const READERS: usize = 16;

/// Bytes of files handed to git at a time.
const BATCH_BYTES: usize = 1024 * 1024;

/// Bytes of objects asked of git at a time.
const ASKED_BYTES: usize = 8 * 1024 * 1024;

/// Most gits that read objects at once, on no more than half the processors.
const GITS: usize = 8;

/// The same where what they read is held in memory.
const GITS_HELD: usize = 4;

/// Fewest objects worth starting another git for. Tests have few files.
const SHARE: usize = if cfg!(test) { 20 } else { 500 };

/// Where a project says how git stores its files.
pub(super) const ATTRIBUTES: &str = ".gitattributes";

/// The command that stores the blobs written to it as one pack.
pub(super) const IMPORT: &[&str] = &[
    "-c",
    "core.compression=1",
    "fast-import",
    "--quiet",
    "--depth=0",
];

impl Shadow {
    /// Fills an empty store with what the project's repository holds of the files
    /// on disk. Whatever is missing afterwards is read from the files themselves.
    pub(super) fn seed(&self) {
        let seeded = Repository::find(&self.workspace).and_then(|repository| {
            let objects = for_git(repository.common.join("objects"));
            // Git takes a list of folders here.
            let separator = if cfg!(windows) { ';' } else { ':' };
            if objects.as_str().contains([separator, '"', '\n']) {
                return None;
            }
            let taken = self.taken_over(&repository)?;
            let taken = self.without_named(taken, &repository)?;
            let (mut entries, converted) = self.compared(taken, &objects)?;
            if !entries.is_empty() {
                self.copy(&entries, &objects).ok()?;
            }
            if converted.is_empty() {
                // Without them the same folders are stored once more, each as a
                // file of its own.
                let _ = self.copy_folders(&repository, &objects);
            }
            entries.extend(self.with_line_ends(&converted, &objects).ok()?);
            rune_core::sort::by(&mut entries, |one, other| {
                one.path.as_bytes().cmp(other.path.as_bytes())
            });
            (!entries.is_empty()).then(|| self.write_index(&entries).ok())?
        });
        if seeded.is_none() {
            let _ = std::fs::remove_file(&self.index);
        }
    }

    /// Makes the index of a store from an earlier version hold every file as it
    /// is, and returns the files that have to be read for it. `None` when the
    /// index has to be made anew.
    ///
    /// Such a store has what git makes of some files when it is told to convert
    /// them. The sizes say which, so the others are not read again.
    pub(super) fn renew(&self) -> Option<Vec<String>> {
        let written = written(&self.index)?;
        let mut entries = git_index::parse(&std::fs::read(&self.index).ok()?, 20)?;
        let as_text = |entry: &Entry| entry.plain && !entry.path.contains('\u{fffd}');
        if !entries.iter().all(as_text) {
            return None;
        }
        let read: Vec<Entry> = entries
            .iter()
            .filter(|entry| is_file(entry) && is_settled(entry, written))
            .cloned()
            .collect();
        let read = match Repository::find(&self.workspace) {
            Some(repository) => self.without_named(read, &repository)?,
            None => read,
        };
        let objects = self.git_dir.join("objects");
        let (mut held, larger) = self.compared(read, &objects)?;
        held.extend(self.with_line_ends(&larger, &objects).ok()?);
        let mut held: HashMap<String, Entry> = held
            .into_iter()
            .map(|entry| (entry.path.clone(), entry))
            .collect();
        let mut again = Vec::new();
        for entry in &mut entries {
            if let Some(same) = held.remove(&entry.path) {
                *entry = same;
            } else {
                // Without a time and a size git reads the file again. Its mode,
                // four bytes from the 24th, stays.
                entry.stat[..24].fill(0);
                entry.stat[28..].fill(0);
                again.push(entry.path.clone());
            }
        }
        self.write_index(&entries).ok()?;
        Some(again)
    }

    /// Drops the files a filter or an encoding is named for: what git holds of
    /// one can be as large as the file and still be something else.
    fn without_named(&self, entries: Vec<Entry>, repository: &Repository) -> Option<Vec<Entry>> {
        let names = |file: &Utf8Path| {
            std::fs::read(file).is_ok_and(|text| {
                let text = String::from_utf8_lossy(&text);
                text.contains("filter") || text.contains("working-tree-encoding")
            })
        };
        let named = names(&repository.common.join("info").join("attributes"))
            || self
                .workspace
                .ancestors()
                .take_while(|folder| folder.starts_with(&repository.root))
                .any(|folder| names(&folder.join(ATTRIBUTES)))
            || entries.iter().any(|entry| {
                entry.path.ends_with(ATTRIBUTES) && names(&self.workspace.join(&entry.path))
            });
        if !named {
            return Some(entries);
        }
        let mut paths = Vec::new();
        for entry in &entries {
            paths.extend_from_slice(entry.path.as_bytes());
            paths.push(0);
        }
        let args = [
            format!("--git-dir={}", for_git(repository.directory.clone())),
            format!("--work-tree={}", for_git(repository.root.clone())),
            "-c".to_owned(),
            "core.fsmonitor=false".to_owned(),
            "check-attr".to_owned(),
            "-z".to_owned(),
            "--stdin".to_owned(),
            "filter".to_owned(),
            "working-tree-encoding".to_owned(),
        ];
        let answer = run_git_named(
            &args,
            "check-attr",
            &self.work_tree,
            &environment(None),
            DEFAULT_DEADLINE,
            Some(&|process| Ok(process.write(&paths, DEFAULT_DEADLINE)?)),
        )
        .ok()?;
        // The path, the attribute and its value, a zero byte after each.
        let fields: Vec<&[u8]> = answer.split(|byte| *byte == 0).collect();
        let (fields, _) = fields.as_chunks::<3>();
        let named: HashSet<&[u8]> = fields
            .iter()
            .filter(|[_, _, value]| !matches!(*value, b"unspecified" | b"unset"))
            .map(|[path, ..]| *path)
            .collect();
        let mut entries = entries;
        entries.retain(|entry| !named.contains(entry.path.as_bytes()));
        Some(entries)
    }

    /// The entries of the repository's index for files of the workspace that are
    /// on disk as they were when git last read them.
    fn taken_over(&self, repository: &Repository) -> Option<Vec<Entry>> {
        let index = repository.directory.join("index");
        // The time is read first: an index written in between is a newer one.
        let written = written(&index)?;
        let private = self.private_files();
        let mut entries = git_index::parse(&std::fs::read(&index).ok()?, 20)?;
        entries.retain_mut(|entry| {
            let Some(path) = entry.path.strip_prefix(&repository.prefix) else {
                return false;
            };
            entry.path = path.to_owned();
            is_settled(entry, written)
                && entry.plain
                // A name that is not text was not read as it is.
                && !entry.path.contains(char::REPLACEMENT_CHARACTER)
                && is_file(entry)
                && u64::from(entry.len()) <= LARGE_FILE_BYTES
                && !private.holds(&self.workspace.join(&entry.path))
        });
        (entries.len() >= MANY).then_some(entries)
    }

    /// Splits the entries into those whose object is the file byte for byte and
    /// those whose file is larger, with the size of the object. The repository may
    /// store other line endings than the file has, or a pointer in place of its
    /// content, and each such conversion changes the size.
    fn compared(
        &self,
        entries: Vec<Entry>,
        objects: &Utf8Path,
    ) -> Option<(Vec<Entry>, Vec<Entry>)> {
        let sizes = in_parts(&entries, GITS, &|part| {
            self.fed(
                &["cat-file", "--batch-check=%(objectsize)"],
                Some(objects),
                &|process| Ok(process.write(&ids(part), DEFAULT_DEADLINE)?),
            )
        });
        let sizes = sizes.ok()?.concat();
        let sizes = String::from_utf8_lossy(&sizes);
        // One line for each id, in order; an object that is not there has words.
        let sizes = sizes.lines().map(|line| line.parse::<u32>().ok());
        let (mut same, mut larger) = (Vec::with_capacity(entries.len()), Vec::new());
        for (entry, size) in entries.into_iter().zip(sizes) {
            match size {
                Some(size) if size == entry.len() => same.push(entry),
                Some(size) if size < entry.len() => larger.push(entry),
                _ => {}
            }
        }
        Some((same, larger))
    }

    /// Stores the files git gave Windows line endings when it wrote them, without
    /// reading a single one: an unchanged file as large as its object with every
    /// line ending written that way is just that. Returns their entries.
    fn with_line_ends(&self, entries: &[Entry], objects: &Utf8Path) -> Result<Vec<Entry>> {
        if entries.len() < MANY {
            return Ok(Vec::new());
        }
        let stored = in_parts(entries, GITS_HELD, &|part| {
            self.convert(part.to_vec(), objects)
        });
        Ok(stored?.concat())
    }

    fn convert(&self, entries: Vec<Entry>, objects: &Utf8Path) -> Result<Vec<Entry>> {
        let mut stored = Vec::new();
        let mut entries = entries.into_iter();
        while !entries.as_slice().is_empty() {
            let mut asked = 0_usize;
            let mut part = Vec::new();
            while asked < ASKED_BYTES
                && let Some(entry) = entries.next()
            {
                asked = asked.saturating_add(entry.len() as usize);
                part.push(entry);
            }
            let held = self.fed(&["cat-file", "--batch"], Some(objects), &|process| {
                Ok(process.write(&ids(&part), DEFAULT_DEADLINE)?)
            })?;
            let mut rest = held.as_slice();
            let mut blobs = Vec::new();
            for mut entry in part {
                // `<id> blob <size>`, a line break, the content and another one.
                let Some(end) = rest.iter().position(|byte| *byte == b'\n') else {
                    break;
                };
                let head = String::from_utf8_lossy(&rest[..end]);
                let size = head.rsplit(' ').next().and_then(|size| size.parse().ok());
                rest = rest.get(end.saturating_add(1)..).unwrap_or_default();
                let Some(size) = size else {
                    continue;
                };
                let content: &[u8] = rest.get(..size).unwrap_or_default();
                rest = rest.get(size.saturating_add(1)..).unwrap_or_default();
                let file = windows_lines(content);
                if file.len() == entry.len() as usize {
                    push_blob(&mut blobs, &file);
                    let digest = sha1::Sha1::new()
                        .chain_update(format!("blob {}\0", file.len()))
                        .chain_update(&file);
                    entry.id = digest.finalize().to_vec();
                    stored.push(entry);
                }
            }
            // Fewer than a hundred would else each get a file of their own.
            let import = [&["-c", "fastimport.unpackLimit=1"], IMPORT].concat();
            self.fed(&import, None, &|process| {
                Ok(process.write(&blobs, WRITE_DEADLINE)?)
            })?;
        }
        Ok(stored)
    }

    /// Copies the objects of these entries into the store.
    ///
    /// Those git has packed are asked for together: one can be held as what differs
    /// from another, and is copied like that only along with it.
    fn copy(&self, entries: &[Entry], objects: &Utf8Path) -> Result<()> {
        let alone = loose(objects);
        let (alone, packed): (Vec<Entry>, Vec<Entry>) = entries
            .iter()
            .cloned()
            .partition(|entry| alone.contains(&entry.id));
        in_parts(&alone, GITS, &|part| self.pack(&ids(part), objects))?;
        if packed.is_empty() {
            return Ok(());
        }
        self.pack(&ids(&packed), objects)
    }

    /// Copies the folders of the last commit into the store. Most are as they were,
    /// and a snapshot then finds them there.
    fn copy_folders(&self, repository: &Repository, objects: &Utf8Path) -> Result<()> {
        let args = [
            format!("--git-dir={}", for_git(repository.directory.clone())),
            "ls-tree".to_owned(),
            "-r".to_owned(),
            "-d".to_owned(),
            "--full-tree".to_owned(),
            format!("HEAD:{}", repository.prefix.trim_end_matches('/')),
        ];
        // A clone that lacks some would fetch them, into the repository.
        let mut environment = environment(None);
        environment.insert("GIT_NO_LAZY_FETCH".to_owned(), "1".to_owned());
        // An older git knows only this, which leaves it no way to reach another.
        environment.insert("GIT_ALLOW_PROTOCOL".to_owned(), "none".to_owned());
        let listed = run_git_named(
            &args,
            "ls-tree",
            &self.work_tree,
            &environment,
            DEFAULT_DEADLINE,
            None,
        )?;
        // `<mode> tree <id>\t<path>`, or `commit` for another repository.
        let folders: String = String::from_utf8_lossy(&listed)
            .lines()
            .filter_map(|line| line.split_once('\t')?.0.split_once(" tree "))
            .flat_map(|(_, id)| [id, "\n"])
            .collect();
        self.pack(folders.as_bytes(), objects)
    }

    /// Copies objects, given by their ids, into the store as one pack.
    fn pack(&self, ids: &[u8], objects: &Utf8Path) -> Result<()> {
        let pack = self.git_dir.join("objects").join("pack").join("pack");
        self.fed(
            &["pack-objects", "--window=0", "-q", pack.as_str()],
            Some(objects),
            &|process| Ok(process.write(ids, DEFAULT_DEADLINE)?),
        )?;
        Ok(())
    }

    /// Writes an index of version 2 with these entries.
    fn write_index(&self, entries: &[Entry]) -> Result<()> {
        let mut bytes = Vec::with_capacity(entries.len().saturating_mul(100));
        bytes.extend_from_slice(b"DIRC");
        bytes.extend_from_slice(&2_u32.to_be_bytes());
        bytes.extend_from_slice(&u32::try_from(entries.len()).unwrap_or(0).to_be_bytes());
        for entry in entries {
            let start = bytes.len();
            bytes.extend_from_slice(&entry.stat);
            bytes.extend_from_slice(&entry.id);
            let name = u16::try_from(entry.path.len()).unwrap_or(0xfff).min(0xfff);
            bytes.extend_from_slice(&name.to_be_bytes());
            bytes.extend_from_slice(entry.path.as_bytes());
            // One to eight zeros round the entry up to eight bytes.
            let used = bytes.len().saturating_sub(start);
            let padded = (used / 8).saturating_add(1).saturating_mul(8);
            bytes.resize(start.saturating_add(padded), 0);
        }
        let digest = sha1::Sha1::digest(&bytes);
        bytes.extend_from_slice(&digest);
        // Half an index would refuse every later command.
        let whole = self.index.with_extension("new");
        paths::write_private_bytes(&whole, &bytes)?;
        Ok(std::fs::rename(&whole, &self.index)?)
    }

    /// Stores the content of these files, so that `git add` finds it there. One
    /// that cannot be read, or changes, is left to `git add`.
    pub(super) fn import(&self, files: &[String]) -> Result<()> {
        if files.len() < MANY {
            return Ok(());
        }
        let threads = std::thread::available_parallelism()
            .map_or(1, std::num::NonZeroUsize::get)
            .min(READERS);
        self.fed(IMPORT, None, &|process| {
            let next = &AtomicUsize::new(0);
            let (sender, batches) = mpsc::sync_channel::<Vec<u8>>(threads);
            std::thread::scope(|scope| {
                for _ in 0..threads {
                    let sender = sender.clone();
                    scope.spawn(move || self.read_blobs(files, next, &sender));
                }
                drop(sender);
                // The first failure drops the receiver, which ends the readers.
                for batch in batches {
                    process.write(&batch, WRITE_DEADLINE)?;
                }
                Ok(())
            })
        })?;
        Ok(())
    }

    /// Reads files, each taken by one thread, into the form `fast-import` takes.
    fn read_blobs(&self, files: &[String], next: &AtomicUsize, sender: &mpsc::SyncSender<Vec<u8>>) {
        let mut batch = Vec::new();
        while let Some(file) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
            let path = self.workspace.join(file);
            let small = std::fs::symlink_metadata(&path)
                .is_ok_and(|meta| meta.is_file() && meta.len() <= LARGE_FILE_BYTES);
            let Some(content) = small.then(|| std::fs::read(&path).ok()).flatten() else {
                continue;
            };
            push_blob(&mut batch, &content);
            if batch.len() >= BATCH_BYTES && sender.send(std::mem::take(&mut batch)).is_err() {
                return;
            }
        }
        let _ = sender.send(batch);
    }

    /// Runs git with `feed` writing what it reads, and with the repository's
    /// objects lent to it, if any.
    fn fed(
        &self,
        args: &[&str],
        objects: Option<&Utf8Path>,
        feed: &dyn Fn(&Process) -> Result<()>,
    ) -> Result<Vec<u8>> {
        Ok(self.snapshot_git_with(args, objects, Some(feed), WRITE_DEADLINE)?)
    }
}

/// Does something with parts of these entries at the same time, `most` at once, and
/// returns what came of each in order.
fn in_parts<T: Send>(
    entries: &[Entry],
    most: usize,
    each: &(dyn Fn(&[Entry]) -> Result<T> + Sync),
) -> Result<Vec<T>> {
    let threads = std::thread::available_parallelism()
        .map_or(1, |count| count.get().div_ceil(2))
        .min(most);
    let part = entries.len().div_ceil(threads).max(SHARE);
    std::thread::scope(|scope| {
        let parts: Vec<_> = entries
            .chunks(part)
            .map(|part| scope.spawn(move || each(part)))
            .collect();
        parts
            .into_iter()
            .map(|part| {
                part.join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    })
}

/// The ids of the objects a repository holds in files of their own.
fn loose(objects: &Utf8Path) -> HashSet<Vec<u8>> {
    let mut found = HashSet::new();
    for first in 0..=u8::MAX {
        let folder = objects.join(format!("{first:02x}"));
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let digits = name.as_encoded_bytes().as_chunks::<2>().0.iter();
            let rest = digits.map(|two| {
                let two = std::str::from_utf8(two).ok()?;
                u8::from_str_radix(two, 16).ok()
            });
            let id: Option<Vec<u8>> = std::iter::once(Some(first)).chain(rest).collect();
            found.extend(id);
        }
    }
    found
}

/// When an index was written, in seconds and nanoseconds.
fn written(index: &Utf8Path) -> Option<(u64, u32)> {
    let written = std::fs::metadata(index).ok()?.modified().ok()?;
    let written = written.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some((written.as_secs(), written.subsec_nanos()))
}

/// Whether a file is as it was when git read it, if its time and size are.
///
/// One as new as the index may have changed again within the same tick of the
/// clock. Some builds of git record whole seconds.
fn is_settled(entry: &Entry, written: (u64, u32)) -> bool {
    let modified = entry.modified();
    if modified.1 == 0 {
        modified.0 < written.0
    } else {
        modified < written
    }
}

/// Whether an entry is a file rather than a link or another repository.
fn is_file(entry: &Entry) -> bool {
    matches!(entry.mode(), 0o100_644 | 0o100_755)
}

/// The content with every line ending written as Windows does.
pub(super) fn windows_lines(content: &[u8]) -> Vec<u8> {
    let mut file = Vec::with_capacity(content.len());
    for line in content.split_inclusive(|byte| *byte == b'\n') {
        match line.strip_suffix(b"\n") {
            Some(text) if !text.ends_with(b"\r") => {
                file.extend_from_slice(text);
                file.extend_from_slice(b"\r\n");
            }
            _ => file.extend_from_slice(line),
        }
    }
    file
}

/// Appends a file's content in the form [`IMPORT`] reads.
pub(super) fn push_blob(batch: &mut Vec<u8>, content: &[u8]) {
    batch.extend_from_slice(format!("blob\ndata {}\n", content.len()).as_bytes());
    batch.extend_from_slice(content);
    batch.push(b'\n');
}

/// The object ids of these entries, one on each line.
fn ids(entries: &[Entry]) -> Vec<u8> {
    let mut text = String::with_capacity(entries.len().saturating_mul(41));
    for entry in entries {
        for byte in &entry.id {
            let _ = write!(text, "{byte:02x}");
        }
        text.push('\n');
    }
    text.into_bytes()
}

#[cfg(test)]
pub(super) mod tests;

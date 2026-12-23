//! The first snapshot of a project, which would otherwise read and store every
//! file of it one at a time.
//!
//! What git already tracks is taken over from the project's own repository: its
//! index says which files are as they were stored, and what they hold is copied
//! into the store as one pack. The repository is only read, and from then on the
//! store does without it, so nothing done to it afterwards, its garbage
//! collection included, can take a checkpoint apart.
//!
//! What git does not track is read by several threads and stored in one pack.
//! A file of its own for each object is what takes the time on Windows, where
//! every new file is scanned as it is closed.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

use camino::Utf8Path;
use rune_core::error::Result;
use rune_core::git_index::{self, Entry, Repository};
use rune_core::paths;
use rune_exec::session::Process;
use sha2::Digest as _;

use super::{DEFAULT_DEADLINE, LARGE_FILE_BYTES, Shadow, WRITE_DEADLINE, for_git};

/// Fewest files for which this is worth more than it costs.
const MANY: usize = 100;

/// Most threads that read files.
const READERS: usize = 16;

/// Bytes of files handed to git at a time.
const BATCH_BYTES: usize = 1024 * 1024;

/// Bytes of objects asked of git at a time.
const ASKED_BYTES: usize = 16 * 1024 * 1024;

/// The command that stores the blobs written to it as one pack.
const IMPORT: &[&str] = &[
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
            let (mut entries, converted) =
                self.compared(self.taken_over(&repository)?, &objects)?;
            if !entries.is_empty() {
                self.copy(&entries, &objects).ok()?;
            }
            entries.extend(self.with_line_ends(converted, &objects).ok()?);
            entries.sort_unstable_by(|one, other| one.path.as_bytes().cmp(other.path.as_bytes()));
            (!entries.is_empty()).then(|| self.write_index(&entries).ok())?
        });
        if seeded.is_none() {
            let _ = std::fs::remove_file(&self.index);
        }
    }

    /// The entries of the repository's index for files of the workspace that are
    /// on disk as they were when git last read them.
    fn taken_over(&self, repository: &Repository) -> Option<Vec<Entry>> {
        let index = repository.directory.join("index");
        // The time is read first: an index written in between is a newer one.
        let written = std::fs::metadata(&index).ok()?.modified().ok()?;
        let written = written.duration_since(std::time::UNIX_EPOCH).ok()?;
        let written = (written.as_secs(), written.subsec_nanos());
        let private = self.private_files();
        let mut entries = git_index::parse(&std::fs::read(&index).ok()?, 20)?;
        entries.retain_mut(|entry| {
            let Some(path) = entry.path.strip_prefix(&repository.prefix) else {
                return false;
            };
            entry.path = path.to_owned();
            // A file as new as the index may have changed again within the same
            // tick of the clock. Some builds of git record whole seconds.
            let modified = entry.modified();
            let older = if modified.1 == 0 {
                modified.0 < written.0
            } else {
                modified < written
            };
            older
                && entry.plain
                // A name that is not text was not read as it is.
                && !entry.path.contains(char::REPLACEMENT_CHARACTER)
                && matches!(entry.mode(), 0o100_644 | 0o100_755)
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
        let sizes = self
            .fed(
                &["cat-file", "--batch-check=%(objectsize)"],
                Some(objects),
                &|process| Ok(process.write(&ids(&entries), DEFAULT_DEADLINE)?),
            )
            .ok()?;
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
    fn with_line_ends(&self, entries: Vec<Entry>, objects: &Utf8Path) -> Result<Vec<Entry>> {
        let mut stored = Vec::new();
        if entries.len() < MANY {
            return Ok(stored);
        }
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
                let mut file = Vec::with_capacity(entry.len() as usize);
                for line in content.split_inclusive(|byte| *byte == b'\n') {
                    match line.strip_suffix(b"\n") {
                        Some(text) if !text.ends_with(b"\r") => {
                            file.extend_from_slice(text);
                            file.extend_from_slice(b"\r\n");
                        }
                        _ => file.extend_from_slice(line),
                    }
                }
                if file.len() == entry.len() as usize {
                    push_blob(&mut blobs, &file);
                    let digest = sha1::Sha1::new()
                        .chain_update(format!("blob {}\0", file.len()))
                        .chain_update(&file);
                    entry.id = digest.finalize().to_vec();
                    stored.push(entry);
                }
            }
            self.fed(IMPORT, None, &|process| {
                Ok(process.write(&blobs, WRITE_DEADLINE)?)
            })?;
        }
        Ok(stored)
    }

    /// Copies the objects of these entries into the store.
    fn copy(&self, entries: &[Entry], objects: &Utf8Path) -> Result<()> {
        let pack = self.git_dir.join("objects").join("pack").join("pack");
        self.fed(
            &["pack-objects", "--window=0", "-q", pack.as_str()],
            Some(objects),
            &|process| Ok(process.write(&ids(entries), DEFAULT_DEADLINE)?),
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

/// Appends a file's content in the form [`IMPORT`] reads.
fn push_blob(batch: &mut Vec<u8>, content: &[u8]) {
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
mod tests;

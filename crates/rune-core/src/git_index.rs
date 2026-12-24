//! Reads the index of a git repository: which files it tracks, what each held
//! and how it was listed when git last looked at it.

use camino::{Utf8Component, Utf8Path, Utf8PathBuf};

/// Where a workspace's repository keeps its files.
#[derive(Debug)]
pub struct Repository {
    /// The top of the work tree.
    pub root: Utf8PathBuf,
    /// The workspace below it, with a trailing slash unless it is the top.
    pub prefix: String,
    /// The work tree's own git directory, which holds the index.
    pub directory: Utf8PathBuf,
    /// The directory all work trees of the repository share.
    pub common: Utf8PathBuf,
}

impl Repository {
    /// Finds the repository a workspace is in, or None when it is in none.
    #[must_use]
    pub fn find(workspace: &Utf8Path) -> Option<Self> {
        let root = workspace
            .ancestors()
            .find(|directory| directory.join(".git").exists())?;
        let git = root.join(".git");
        let directory = if git.is_dir() {
            git
        } else {
            let text = std::fs::read_to_string(&git).ok()?;
            root.join(text.strip_prefix("gitdir:")?.trim())
        };
        let common = common_directory(&directory);
        let below = workspace.strip_prefix(root).ok()?.as_str();
        Some(Self {
            prefix: if below.is_empty() {
                String::new()
            } else {
                format!("{}/", below.replace('\\', "/"))
            },
            root: root.to_owned(),
            directory,
            common,
        })
    }
}

/// The directory all work trees of a repository share, given the git directory
/// of one.
#[must_use]
pub fn common_directory(directory: &Utf8Path) -> Utf8PathBuf {
    std::fs::read_to_string(directory.join("commondir")).map_or_else(
        |_| directory.to_owned(),
        |text| step_by_step(directory, text.trim()),
    )
}

/// A path as git writes it in its files, from a directory. Windows does not
/// follow `..` in a resolved path, so each step is taken here.
#[must_use]
pub fn step_by_step(from: &Utf8Path, path: &str) -> Utf8PathBuf {
    let mut reached = from.to_owned();
    for part in Utf8Path::new(path).components() {
        match part {
            Utf8Component::ParentDir => {
                reached.pop();
            }
            other => reached.push(other.as_str()),
        }
    }
    reached
}

/// Mode of an entry that is another repository's commit.
pub const SUBMODULE: u32 = 0o160_000;

/// Modes an index entry can have: files, links, submodules and, in a sparse
/// index, whole directories.
const MODES: &[u32] = &[0o100_644, 0o100_755, 0o120_000, SUBMODULE, 0o040_000];

/// Bytes of an entry before the object id: two times, where the file is, its
/// mode, its owner and its size.
pub const STAT_BYTES: usize = 40;

/// One tracked file.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Entry {
    /// The path from the top of the work tree, with `/` between its parts.
    pub path: String,
    /// How the file was listed, as the index has it.
    pub stat: [u8; STAT_BYTES],
    /// The object id, 20 bytes for SHA-1 and 32 for SHA-256.
    pub id: Vec<u8>,
    /// Whether nothing about the entry is out of the ordinary: it is merged, and
    /// not marked to be passed over.
    pub plain: bool,
}

impl Entry {
    fn word(&self, at: usize) -> u32 {
        word(&self.stat, at).unwrap_or_default()
    }

    /// The file's mode as git records it.
    #[must_use]
    pub fn mode(&self) -> u32 {
        self.word(24)
    }

    /// When the file was last modified, in seconds and nanoseconds.
    #[must_use]
    pub fn modified(&self) -> (u64, u32) {
        (u64::from(self.word(8)), self.word(12))
    }

    /// The file's size, the low 32 bits of it.
    #[must_use]
    pub fn len(&self) -> u32 {
        self.word(36)
    }

    /// Whether the size on record is zero, which is also how git marks an entry
    /// it cannot vouch for.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn word(bytes: &[u8], at: usize) -> Option<u32> {
    let bytes = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(bytes.try_into().ok()?))
}

/// Reads the entries of an index file of versions 2 to 4, whose object ids are
/// `id_len` bytes. None for any other form, a split index among them.
#[must_use]
pub fn parse(bytes: &[u8], id_len: usize) -> Option<Vec<Entry>> {
    if bytes.get(..4)? != b"DIRC" {
        return None;
    }
    let version = word(bytes, 4)?;
    if !(2..=4).contains(&version) {
        return None;
    }
    let count = usize::try_from(word(bytes, 8)?).ok()?;
    let mut entries = Vec::with_capacity(count.min(bytes.len() / 62));
    let mut at = 12_usize;
    let mut path: Vec<u8> = Vec::new();
    for _ in 0..count {
        let start = at;
        let stat: [u8; STAT_BYTES] = bytes
            .get(at..at.checked_add(STAT_BYTES)?)?
            .try_into()
            .ok()?;
        at = at.checked_add(STAT_BYTES)?;
        let id = bytes.get(at..at.checked_add(id_len)?)?.to_vec();
        at = at.checked_add(id_len)?;
        let flags = *bytes.get(at)?;
        // Bit 0x40 says that two more bytes of flags follow.
        let extended = version >= 3 && flags & 0x40 != 0;
        // The other bits: assumed unchanged, and which side of a merge it is.
        let plain = !extended && flags & 0xb0 == 0;
        at = at.checked_add(if extended { 4 } else { 2 })?;
        if version == 4 {
            // The path shares a start with the one before it.
            let (cut, read) = varint(bytes.get(at..)?)?;
            at = at.checked_add(read)?;
            path.truncate(path.len().checked_sub(cut)?);
        } else {
            path.clear();
        }
        let name = bytes.get(at..)?;
        let end = name.iter().position(|byte| *byte == 0)?;
        path.extend_from_slice(name.get(..end)?);
        at = at.checked_add(end)?;
        if version == 4 {
            at = at.checked_add(1)?;
        } else {
            // One to eight zeros round the entry up to eight bytes.
            let used = at.checked_sub(start)?;
            at = at.checked_add(8_usize.checked_sub(used % 8)?)?;
        }
        let entry = Entry {
            path: String::from_utf8_lossy(&path).into_owned(),
            stat,
            id,
            plain,
        };
        if !MODES.contains(&entry.mode()) {
            return None;
        }
        entries.push(entry);
    }
    // A split index keeps most of its entries in another file.
    let extensions = bytes.get(at..)?;
    if extensions.get(..4) == Some(b"link") {
        return None;
    }
    (extensions.len() >= id_len).then_some(entries)
}

/// Reads the variable-width number of a version 4 entry, and its width.
fn varint(bytes: &[u8]) -> Option<(usize, usize)> {
    let mut value = 0_usize;
    for (at, byte) in bytes.iter().enumerate().take(5) {
        value = value.checked_shl(7)? | usize::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            return Some((value, at.saturating_add(1)));
        }
        value = value.checked_add(1)?;
    }
    None
}

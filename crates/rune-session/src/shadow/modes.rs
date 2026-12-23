//! Who may read a file, which git does not record: a tree tells only whether a
//! file can be run.
//!
//! A file that is replaced keeps the permissions it has. For one that is gone the
//! store notes them, at each snapshot, wherever they are not what a new file gets,
//! so that what only its owner could read is not brought back for everyone.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::error::Result;
use rune_core::{git_index, paths};

use super::Shadow;

/// Permissions by path, those of folders among them.
pub(super) type Modes = BTreeMap<String, u32>;

impl Shadow {
    fn modes_file(&self) -> Utf8PathBuf {
        self.git_dir.join("rune-modes")
    }

    /// What the last snapshots noted.
    pub(super) fn modes(&self) -> Modes {
        // `<octal> <path>`, a zero byte after each.
        std::fs::read_to_string(self.modes_file())
            .unwrap_or_default()
            .split_terminator('\0')
            .filter_map(|line| {
                let (bits, path) = line.split_once(' ')?;
                Some((path.to_owned(), u32::from_str_radix(bits, 8).ok()?))
            })
            .collect()
    }

    /// Notes the permissions of the files now in the index and of their folders.
    /// What is gone keeps its note. A failure leaves the notes as they were.
    pub(super) fn record_modes(&self) {
        let index = std::fs::read(&self.index).ok();
        let Some(entries) = index.and_then(|bytes| git_index::parse(&bytes, 20)) else {
            return;
        };
        let Ok(usual) = usual(&self.git_dir.join("rune-usual")) else {
            return;
        };
        let before = self.modes();
        let mut modes = before.clone();
        let mut note = |path: &str, usual: u32, readable: u32| {
            let Ok(meta) = std::fs::symlink_metadata(self.workspace.join(path)) else {
                return;
            };
            let bits = meta.permissions().mode() & 0o777;
            // Also where new files are closed today: they may not be tomorrow.
            if meta.is_symlink() || (bits == usual && bits & readable == readable) {
                modes.remove(path);
            } else {
                modes.insert(path.to_owned(), bits);
            }
        };
        let mut folders = BTreeSet::new();
        for entry in &entries {
            let usual = with_run(usual, entry.mode() == 0o100_755);
            note(&entry.path, usual, 0o044);
            let mut path = entry.path.as_str();
            while let Some((folder, _)) = path.rsplit_once('/')
                && folders.insert(folder)
            {
                path = folder;
            }
        }
        for folder in folders {
            note(folder, with_run(usual, true), 0o055);
        }
        if modes != before {
            let mut text = String::new();
            for (path, bits) in modes {
                let _ = write!(text, "{bits:o} {path}\0");
            }
            let _ = paths::write_private_atomic(&self.modes_file(), &text);
        }
    }

    /// Makes the folders above a path that are not there, as they were.
    pub(super) fn make_folders(&self, path: &str, modes: &Modes) -> Result<()> {
        for (at, _) in path.match_indices('/') {
            let folder = &path[..at];
            let place = self.workspace.join(folder);
            if place.is_dir() {
                continue;
            }
            std::fs::create_dir(&place)?;
            if let Some(bits) = modes.get(folder) {
                // Its owner has to be able to write what was in it.
                let bits = std::fs::Permissions::from_mode(*bits | 0o700);
                std::fs::set_permissions(&place, bits)?;
            }
        }
        Ok(())
    }
}

/// The permissions a new file gets here, seen from one made at `path` for it.
fn usual(path: &Utf8Path) -> Result<u32> {
    let _ = std::fs::remove_file(path);
    let made = std::fs::File::create(path)?.metadata()?;
    let _ = std::fs::remove_file(path);
    Ok(made.permissions().mode() & 0o777)
}

/// These permissions for a file that can be run, by whoever can read it, or not.
const fn with_run(bits: u32, runs: bool) -> u32 {
    if runs {
        bits | ((bits & 0o444) >> 2)
    } else {
        bits & !0o111
    }
}

/// Writes `temporary`, which is to replace `destination`. Nobody else can read it
/// before it has the permissions it is to have.
pub(super) fn write(
    temporary: &Utf8Path,
    destination: &Utf8Path,
    recorded: Option<u32>,
    runs: bool,
    bytes: &[u8],
) -> Result<()> {
    let mut file = std::fs::File::create(temporary)?;
    let usual = file.metadata()?.permissions().mode() & 0o777;
    let replaced = std::fs::symlink_metadata(destination)
        .ok()
        .filter(std::fs::Metadata::is_file)
        .map(|meta| meta.permissions().mode() & 0o777);
    let bits = with_run(replaced.or(recorded).unwrap_or(usual), runs);
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(bytes)?;
    Ok(file.set_permissions(std::fs::Permissions::from_mode(bits))?)
}

//! The folder a conversation's commands see as `/tmp`, on Linux.
//!
//! The sandbox there hides the machine's own `/tmp`. An empty one for each command
//! would lose what a command put there for the next, such as the output of a test
//! run to be searched. So a conversation has one folder of its own, which only the
//! user can open and which goes with the conversation.

use camino::{Utf8Path, Utf8PathBuf};

/// Where the folders are made.
const PARENT: &str = "/tmp";
/// How their names begin. The number of the process follows.
const PREFIX: &str = "rune-tmp-";

/// One folder, removed when this is dropped.
#[derive(Debug)]
pub(crate) struct Scratch {
    folder: Utf8PathBuf,
    /// Held for as long as the folder is in use. The system lets go of it when the
    /// process ends, however that is, which tells the next one that nobody needs the
    /// folder any more. The number of a process would not: one in a container does not
    /// see those outside.
    _held: std::fs::File,
}

impl Scratch {
    /// Makes a folder, or none where that fails: commands then see an empty one each.
    pub(crate) fn make() -> Option<Self> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Self::sweep(Utf8Path::new(PARENT));
        // Another process may sweep it away before it is held.
        (0..3)
            .find_map(|_| {
                let number = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                // The time tells apart a number that another process had before.
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |since| since.as_micros());
                let name = format!("{PREFIX}{}-{number}-{now:x}", std::process::id());
                let folder = Utf8Path::new(PARENT).join(name);
                create(&folder).ok()?;
                let held = std::fs::File::open(&folder).ok()?;
                held.try_lock().ok()?;
                let scratch = Self {
                    folder,
                    _held: held,
                };
                scratch.is_there().then_some(scratch)
            })
            .inspect(Self::hold_named)
    }

    /// Whether the folder still exists. Systems clean `/tmp` of what is some days old.
    pub(crate) fn is_there(&self) -> bool {
        self.folder.is_dir()
    }

    /// The folder.
    pub(crate) fn path(&self) -> &Utf8Path {
        &self.folder
    }

    /// Makes the folder that `TMPDIR` names when it is one in `/tmp`, which would be
    /// missing otherwise.
    fn hold_named(&self) {
        if let Ok(named) = std::env::var("TMPDIR")
            && let Ok(inside) = Utf8Path::new(&named).strip_prefix(PARENT)
            && !inside
                .components()
                .any(|part| part == camino::Utf8Component::ParentDir)
        {
            let _ = std::fs::create_dir_all(self.folder.join(inside));
        }
    }

    /// Removes the folders nobody holds, such as that of a process that was killed.
    fn sweep(parent: &Utf8Path) {
        let Ok(entries) = std::fs::read_dir(parent) else {
            return;
        };
        for entry in entries.flatten() {
            let ours = entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(PREFIX));
            // Another user's cannot be opened, let alone removed.
            if ours
                && entry.file_type().is_ok_and(|kind| kind.is_dir())
                && let Ok(folder) = std::fs::File::open(entry.path())
                && folder.try_lock().is_ok()
            {
                remove(&entry.path());
            }
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        remove(self.folder.as_std_path());
    }
}

/// Removes a folder with everything in it, also what was made read-only, as caches of
/// packages are.
fn remove(folder: &std::path::Path) {
    if std::fs::remove_dir_all(folder).is_err() {
        open_up(folder);
        let _ = std::fs::remove_dir_all(folder);
    }
}

/// Lets the owner write in a folder and those below it. Links are not followed.
fn open_up(folder: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700));
    }
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            open_up(&entry.path());
        }
    }
}

/// Makes a folder that was not there, for the user alone.
fn create(folder: &Utf8Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(folder)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_goes_with_its_conversation_and_after_a_process_that_died() {
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = Scratch::make().expect("folder");
        let path = scratch.path().to_owned();
        let mode = std::fs::metadata(&path).expect("made").permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        let parent = tempfile::tempdir().expect("tempdir");
        let parent = Utf8Path::from_path(parent.path()).expect("utf8");
        let dead = parent.join(format!("{PREFIX}1-0-1"));
        let alive = parent.join(format!("{PREFIX}2-0-1"));
        let other = parent.join("rune-notes");
        for folder in [&dead, &alive, &other] {
            std::fs::create_dir_all(folder.join("cache")).expect("create");
            std::fs::write(folder.join("cache/file"), "x").expect("write");
            let read_only = std::fs::Permissions::from_mode(0o500);
            std::fs::set_permissions(folder.join("cache"), read_only).expect("mode");
        }
        let held = std::fs::File::open(&alive).expect("open");
        held.lock().expect("held");
        Scratch::sweep(parent);
        assert!(!dead.exists());
        assert!(alive.exists() && other.exists());
        for folder in [&alive, &other] {
            remove(folder.as_std_path());
        }
        std::fs::remove_dir_all(&path).expect("cleaned by the system");
        assert!(!scratch.is_there());
        drop(scratch);
        assert!(!path.exists());
    }
}

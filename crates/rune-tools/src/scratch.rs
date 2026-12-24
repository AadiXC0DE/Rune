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
pub(crate) struct Scratch(Utf8PathBuf);

impl Scratch {
    /// Makes a folder, or none where that fails: commands then see an empty one each.
    pub(crate) fn make() -> Option<Self> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Self::sweep(Utf8Path::new(PARENT));
        let number = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // The time tells apart a number that another process had before.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_micros());
        let name = format!("{PREFIX}{}-{number}-{now:x}", std::process::id());
        let folder = Utf8Path::new(PARENT).join(name);
        create(&folder).ok()?;
        let scratch = Self(folder);
        scratch.hold_named();
        Some(scratch)
    }

    /// The folder.
    pub(crate) fn path(&self) -> &Utf8Path {
        &self.0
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
            let _ = std::fs::create_dir_all(self.0.join(inside));
        }
    }

    /// Removes the folders of processes that are gone, such as one that was killed.
    fn sweep(parent: &Utf8Path) {
        let Ok(entries) = std::fs::read_dir(parent) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let owner = name
                .to_str()
                .and_then(|name| name.strip_prefix(PREFIX)?.split('-').next())
                .and_then(|owner| owner.parse::<u32>().ok());
            if let Some(owner) = owner
                && !std::path::Path::new(&format!("/proc/{owner}")).exists()
                && entry.file_type().is_ok_and(|kind| kind.is_dir())
            {
                // Another user's cannot be opened, let alone removed.
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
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
        // No process has the largest number there can be.
        let dead = parent.join(format!("{PREFIX}4294967295-0-1"));
        let alive = parent.join(format!("{PREFIX}{}-0-1", std::process::id()));
        let other = parent.join(format!("{PREFIX}notes"));
        for folder in [&dead, &alive, &other] {
            std::fs::create_dir(folder).expect("create");
            std::fs::write(folder.join("file"), "x").expect("write");
        }
        Scratch::sweep(parent);
        assert!(!dead.exists());
        assert!(alive.exists() && other.exists());
        drop(scratch);
        assert!(!path.exists());
    }
}

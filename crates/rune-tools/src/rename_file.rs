//! The `rename_file` tool.

use rune_core::error::{ErrorCode, Result, RuneError};

use crate::contract::{Activity, ExecutionContext, Tool, ToolOutput, validate_closed_arguments};
use crate::workspace::shown_path;
use crate::{mutation, workspace};

/// Moves a regular file to a new, unused name.
#[derive(Clone, Copy, Debug, Default)]
pub struct RenameFile;

impl Tool for RenameFile {
    fn name(&self) -> &'static str {
        "rename_file"
    }

    fn description(&self) -> &'static str {
        "Rename or move a regular file. new_path must not exist; its parent directory must."
    }

    fn input_schema(&self) -> serde_json::Value {
        rune_core::tool_schema!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string"
                },
                "new_path": {
                    "type": "string"
                }
            },
            "required": ["path", "new_path"],
            "additionalProperties": false
        })
    }

    fn activity(&self) -> Activity {
        Activity::Write
    }

    fn permission_target(&self, arguments: &serde_json::Value) -> Option<String> {
        arguments
            .get("path")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    }

    fn call(
        &self,
        arguments: &serde_json::Value,
        context: &ExecutionContext,
    ) -> Result<ToolOutput> {
        context.check_cancelled()?;
        validate_closed_arguments(arguments, &self.input_schema())?;
        let raw = mutation::required_string(self.name(), arguments, "path")?;
        let new_raw = mutation::required_string(self.name(), arguments, "new_path")?;
        let path = workspace::resolve(context, raw)?.path;
        let new_path = workspace::resolve(context, new_raw)?.path;
        let metadata = std::fs::symlink_metadata(&path).map_err(|err| {
            RuneError::new(
                if err.kind() == std::io::ErrorKind::NotFound {
                    ErrorCode::NotFound
                } else {
                    ErrorCode::UnsafePath
                },
                format!("cannot inspect rename source `{path}`: {err}"),
            )
        })?;
        if !metadata.file_type().is_file() {
            return Err(RuneError::new(
                ErrorCode::UnsafePath,
                format!("rename source `{path}` must be a regular file"),
            ));
        }
        // The same file under another spelling, where the file system ignores
        // case: nothing is there to be replaced.
        let respelled = changes_case_only(&path, &new_path);
        match std::fs::symlink_metadata(&new_path) {
            Ok(_) if respelled => {}
            Ok(_) => {
                return Err(RuneError::new(
                    ErrorCode::AlreadyExists,
                    format!("rename destination `{new_path}` already exists"),
                )
                .with_hint("choose an unused destination path"));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(RuneError::new(
                    ErrorCode::UnsafePath,
                    format!("cannot inspect rename destination `{new_path}`: {err}"),
                ));
            }
        }
        context.check_cancelled()?;
        let renamed = if respelled {
            std::fs::rename(&path, &new_path)
        } else {
            rename_no_replace(&path, &new_path)
        };
        renamed.map_err(|err| {
            RuneError::new(
                if err.kind() == std::io::ErrorKind::AlreadyExists {
                    ErrorCode::AlreadyExists
                } else {
                    ErrorCode::UnsafePath
                },
                format!("cannot rename `{path}` to `{new_path}`: {err}"),
            )
            .with_hint(
                "ensure the destination parent exists and both paths are on the same filesystem",
            )
        })?;
        Ok(ToolOutput::success(format!(
            "Renamed `{}` to `{}`",
            shown_path(context, &path),
            shown_path(context, &new_path)
        )))
    }
}

/// Whether two paths are one file whose name is to change in case alone.
fn changes_case_only(path: &camino::Utf8Path, new_path: &camino::Utf8Path) -> bool {
    let (Some(old), Some(new)) = (path.file_name(), new_path.file_name()) else {
        return false;
    };
    old != new
        && old.to_lowercase() == new.to_lowercase()
        && same_file::is_same_file(path, new_path).unwrap_or(false)
}

// Both names change in one filesystem operation. Never emulate this with
// link/unlink: the source pathname may be replaced between those operations.
fn rename_no_replace(
    source: &camino::Utf8Path,
    destination: &camino::Utf8Path,
) -> std::io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    {
        rustix::fs::renameat_with(
            rustix::fs::CWD,
            source.as_std_path(),
            rustix::fs::CWD,
            destination.as_std_path(),
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .map_err(Into::into)
    }
    #[cfg(windows)]
    {
        rune_exec::rename_no_replace(source.as_std_path(), destination.as_std_path())
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        windows
    )))]
    {
        let _ = (source, destination);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "atomic no-replace rename is unavailable on this platform",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use camino::Utf8Path;
    use serde_json::json;

    #[cfg(target_os = "linux")]
    #[test]
    fn rename_changes_both_names_atomically() {
        use rustix::fs::inotify;
        let dir = tempfile::tempdir().expect("workspace");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let source = root.join("source");
        let destination = root.join("destination");
        std::fs::write(&source, "original").expect("source");
        let watch = inotify::init(inotify::CreateFlags::NONBLOCK).expect("inotify");
        inotify::add_watch(&watch, dir.path(), inotify::WatchFlags::ALL_EVENTS).expect("watch");
        rename_no_replace(&source, &destination).expect("rename");
        // A link/unlink implementation produces CREATE and DELETE instead of
        // the paired move events from one atomic operation.
        let mut buffer = [std::mem::MaybeUninit::uninit(); 1024];
        let mut events = inotify::Reader::new(watch, &mut buffer);
        let from = events.next().expect("source event");
        assert!(from.events().contains(inotify::ReadFlags::MOVED_FROM));
        let cookie = from.cookie();
        let to = events.next().expect("destination event");
        assert!(to.events().contains(inotify::ReadFlags::MOVED_TO));
        assert_eq!(to.cookie(), cookie);
        std::fs::write(&source, "replacement").expect("concurrent replacement");
        assert_eq!(
            std::fs::read(&source).expect("replacement survives"),
            b"replacement"
        );
        assert_eq!(
            std::fs::read(&destination).expect("destination"),
            b"original"
        );
    }

    #[test]
    fn destination_created_after_precheck_is_preserved() {
        let dir = tempfile::tempdir().expect("workspace");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let source = root.join("source");
        let destination = root.join("destination");
        std::fs::write(&source, "source").expect("source");
        assert!(!destination.exists());
        std::fs::write(&destination, "concurrent").expect("concurrent destination");
        assert_eq!(
            rename_no_replace(&source, &destination)
                .expect_err("no overwrite")
                .kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read(&source).expect("source"), b"source");
        assert_eq!(
            std::fs::read(&destination).expect("destination"),
            b"concurrent"
        );
    }

    #[test]
    fn a_rename_preserves_binary_contents_and_permissions() {
        let dir = tempfile::tempdir().expect("workspace");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let source = root.join("before.bin");
        std::fs::write(&source, [0, 255, 13, 10]).expect("fixture");
        let permissions = std::fs::metadata(&source).expect("metadata").permissions();
        let output = RenameFile
            .call(
                &json!({"path": "before.bin", "new_path": "after.bin"}),
                &ExecutionContext::new(root.to_owned()),
            )
            .expect("rename");
        assert!(!output.is_error);
        assert!(!source.exists());
        assert_eq!(
            std::fs::read(root.join("after.bin")).expect("read"),
            [0, 255, 13, 10]
        );
        assert_eq!(
            std::fs::metadata(root.join("after.bin"))
                .expect("metadata")
                .permissions(),
            permissions
        );
    }

    #[test]
    fn either_path_outside_the_roots_is_refused() {
        let dir = tempfile::tempdir().expect("workspace");
        let outside = tempfile::tempdir().expect("outside");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        std::fs::write(root.join("inside"), "inside").expect("fixture");
        let external = outside.path().join("outside");
        std::fs::write(&external, "outside").expect("fixture");
        for arguments in [
            json!({"path": "inside", "new_path": outside.path().join("new")}),
            json!({"path": external, "new_path": "new"}),
        ] {
            let err = RenameFile
                .call(&arguments, &ExecutionContext::new(root.to_owned()))
                .expect_err("refused");
            assert_eq!(err.code(), ErrorCode::PathOutsideWorkspace);
        }
        assert_eq!(
            std::fs::read_to_string(root.join("inside")).expect("read"),
            "inside"
        );
        assert_eq!(std::fs::read_to_string(&external).expect("read"), "outside");
        assert!(!root.join("new").exists());
        assert!(!outside.path().join("new").exists());
    }

    #[test]
    fn existing_destinations_directories_missing_parents_and_missing_sources_are_refused() {
        let dir = tempfile::tempdir().expect("workspace");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        std::fs::write(root.join("source"), "source").expect("fixture");
        std::fs::write(root.join("existing"), "keep").expect("fixture");
        std::fs::create_dir(root.join("directory")).expect("directory");
        for (path, new_path, code) in [
            ("source", "existing", ErrorCode::AlreadyExists),
            ("source", "source", ErrorCode::AlreadyExists),
            ("directory", "new", ErrorCode::UnsafePath),
            ("source", "missing/new", ErrorCode::UnsafePath),
            ("missing", "new", ErrorCode::NotFound),
        ] {
            let err = RenameFile
                .call(
                    &json!({"path": path, "new_path": new_path}),
                    &ExecutionContext::new(root.to_owned()),
                )
                .expect_err("refused");
            assert_eq!(err.code(), code);
        }
        assert_eq!(
            std::fs::read_to_string(root.join("source")).expect("read"),
            "source"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("existing")).expect("read"),
            "keep"
        );
        assert!(!root.join("new").exists());
    }

    #[test]
    fn cancelled_and_malformed_calls_leave_the_source_unchanged() {
        let dir = tempfile::tempdir().expect("workspace");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        std::fs::write(root.join("source"), "keep").expect("fixture");
        for arguments in [
            json!({"path": "source"}),
            json!({"path": "source", "new_path": 1}),
            json!({"path": "source", "new_path": ""}),
        ] {
            assert!(
                RenameFile
                    .call(&arguments, &ExecutionContext::new(root.to_owned()))
                    .is_err()
            );
        }
        let context = ExecutionContext::new(root.to_owned());
        context.cancellation().cancel();
        assert_eq!(
            RenameFile
                .call(&json!({"path": "source", "new_path": "new"}), &context)
                .expect_err("cancelled")
                .code(),
            ErrorCode::Cancelled
        );
        assert_eq!(
            std::fs::read_to_string(root.join("source")).expect("read"),
            "keep"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_cannot_redirect_a_rename_outside_the_workspace() {
        let dir = tempfile::tempdir().expect("workspace");
        let outside = tempfile::tempdir().expect("outside");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        std::fs::write(root.join("source"), "keep").expect("fixture");
        std::os::unix::fs::symlink(outside.path(), root.join("escape")).expect("link");
        std::os::unix::fs::symlink(root.join("source"), root.join("link")).expect("link");
        for (path, new_path, code) in [
            ("source", "escape/new", ErrorCode::PathOutsideWorkspace),
            ("link", "new", ErrorCode::UnsafePath),
            ("source", "link", ErrorCode::AlreadyExists),
        ] {
            assert_eq!(
                RenameFile
                    .call(
                        &json!({"path": path, "new_path": new_path}),
                        &ExecutionContext::new(root.to_owned())
                    )
                    .expect_err("refused")
                    .code(),
                code
            );
        }
        assert_eq!(
            std::fs::read_to_string(root.join("source")).expect("read"),
            "keep"
        );
        assert!(!outside.path().join("new").exists());
    }

    #[test]
    fn a_name_can_change_in_case_alone() {
        let dir = tempfile::tempdir().expect("workspace");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        std::fs::write(root.join("readme.md"), "text").expect("file");
        // Where case counts, another file may have the other name.
        let ignores_case = root.join("README.MD").exists();
        let context = ExecutionContext::new(root.to_owned());
        let rename = |from: &str, to: &str| {
            RenameFile.call(&json!({ "path": from, "new_path": to }), &context)
        };
        rename("readme.md", "README.md").expect("renamed");
        let names: Vec<String> = std::fs::read_dir(root)
            .expect("folder")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .into_string()
                    .expect("utf8")
            })
            .collect();
        assert_eq!(names, ["README.md"]);
        assert_eq!(
            std::fs::read(root.join("README.md")).expect("file"),
            b"text"
        );
        // Another file under the new name still stops it.
        std::fs::write(root.join("other.md"), "other").expect("file");
        rename("other.md", "README.md").expect_err("exists");
        if !ignores_case {
            std::fs::write(root.join("readme.md"), "second").expect("file");
            rename("readme.md", "README.md").expect_err("exists");
        }
    }
}

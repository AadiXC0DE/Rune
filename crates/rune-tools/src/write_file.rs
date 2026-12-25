//! The `write_file` tool.

use rune_core::error::Result;

use crate::contract::{Activity, ExecutionContext, Tool, ToolOutput, validate_closed_arguments};
use crate::mutation;
use crate::workspace::{resolve, shown_path};

/// Replaces a whole file, creating it when it does not exist.
#[derive(Clone, Copy, Debug, Default)]
pub struct WriteFile;

impl WriteFile {
    /// Creates the tool.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Tool for WriteFile {
    fn name(&self) -> &'static str {
        "write_file"
    }

    fn description(&self) -> &'static str {
        "Write a whole file, creating missing parent directories."
    }

    fn input_schema(&self) -> serde_json::Value {
        rune_core::tool_schema!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string"
                },
                "content": {
                    "type": "string",
                    "description": "Complete new contents."
                }
            },
            "required": ["path", "content"],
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
        let content = mutation::required_string(self.name(), arguments, "content")?;
        // Resolved the way a read is, so a write cannot reach where a read of
        // the same path would be refused.
        let path = resolve(context, raw)?.path;
        let prepared = mutation::prepare_rewrite(&path, content)?;
        context.check_cancelled()?;
        let diff = mutation::shown_diff(prepared.preview());
        let applied = mutation::apply(prepared)?;
        let mut output = ToolOutput::success(format!(
            "Wrote `{}` ({})",
            shown_path(context, applied.path()),
            mutation::detail(&applied)
        ));
        output.diff = diff;
        crate::edit_check::add_note(&mut output, &[applied], context);
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use camino::Utf8PathBuf;
    use rune_core::error::ErrorCode;
    use serde_json::json;

    fn workspace() -> (tempfile::TempDir, ExecutionContext) {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let path = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8 path");
        (dir, ExecutionContext::new(path))
    }

    fn path_of(dir: &tempfile::TempDir, name: &str) -> std::path::PathBuf {
        dir.path().join(name)
    }

    #[test]
    fn the_schema_requires_a_path_and_content() {
        let schema = WriteFile.input_schema();
        let required: Vec<&str> = schema["required"]
            .as_array()
            .expect("required")
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect();
        assert_eq!(required, ["path", "content"]);
        assert_eq!(schema["additionalProperties"], false);
    }

    #[test]
    fn a_whole_file_write_keeps_an_existing_bom() {
        let (dir, context) = workspace();
        std::fs::write(path_of(&dir, "bom.txt"), "\u{FEFF}old\n").expect("seed");
        WriteFile
            .call(&json!({ "path": "bom.txt", "content": "new\n" }), &context)
            .expect("call");
        assert_eq!(
            std::fs::read(path_of(&dir, "bom.txt")).expect("read"),
            b"\xEF\xBB\xBFnew\n"
        );
    }

    /// `read_file` does not show the carriage returns, so the text comes without.
    #[test]
    fn a_whole_file_write_keeps_the_line_endings_of_the_file() {
        let (dir, context) = workspace();
        for (old, content, written) in [
            ("a\r\nb\r\n", "a\nc\n", "a\r\nc\r\n"),
            ("a\r\nb\n", "a\nc\n", "a\nc\n"),
            ("a\nb\n", "a\nc\n", "a\nc\n"),
            ("a\r\nb\r\n", "a\r\nc\n", "a\r\nc\n"),
            ("no line end", "a\nc\n", "a\nc\n"),
        ] {
            std::fs::write(path_of(&dir, "x.bat"), old).expect("seed");
            WriteFile
                .call(&json!({ "path": "x.bat", "content": content }), &context)
                .expect("call");
            let found = std::fs::read_to_string(path_of(&dir, "x.bat")).expect("read");
            assert_eq!(found, written, "{old:?} with {content:?}");
        }
    }

    #[test]
    fn a_whole_file_write_does_not_double_a_bom() {
        let (dir, context) = workspace();
        std::fs::write(path_of(&dir, "bom.txt"), "\u{FEFF}old\n").expect("seed");
        WriteFile
            .call(
                &json!({ "path": "bom.txt", "content": "\u{FEFF}new\n" }),
                &context,
            )
            .expect("call");
        assert_eq!(
            std::fs::read(path_of(&dir, "bom.txt")).expect("read"),
            b"\xEF\xBB\xBFnew\n"
        );
        // A new file is written as given.
        WriteFile
            .call(
                &json!({ "path": "plain.txt", "content": "new\n" }),
                &context,
            )
            .expect("call");
        assert_eq!(
            std::fs::read(path_of(&dir, "plain.txt")).expect("read"),
            b"new\n"
        );
    }

    #[test]
    fn a_write_creates_the_file_and_reports_the_size() {
        let (dir, context) = workspace();
        let output = WriteFile
            .call(
                &json!({ "path": "notes/one.txt", "content": "hello\n" }),
                &context,
            )
            .expect("call");
        assert!(!output.is_error);
        // The resolved path uses native separators; only its stable suffix matters.
        assert!(
            output.text.replace('\\', "/").contains("notes/one.txt"),
            "{}",
            output.text
        );
        assert!(output.text.contains("new file, 1 line"), "{}", output.text);
        assert_eq!(
            std::fs::read(path_of(&dir, "notes/one.txt")).expect("read"),
            b"hello\n"
        );
    }

    #[test]
    fn a_write_replaces_the_previous_contents_and_reports_the_delta() {
        let (dir, context) = workspace();
        std::fs::write(path_of(&dir, "one.txt"), "short\n").expect("seed");
        let output = WriteFile
            .call(
                &json!({ "path": "one.txt", "content": "a much longer body\n" }),
                &context,
            )
            .expect("call");
        // One line replaced by one line.
        assert!(output.text.contains("+1 -1"), "{}", output.text);
        assert_eq!(
            std::fs::read(path_of(&dir, "one.txt")).expect("read"),
            b"a much longer body\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_permission_denied_write_retains_its_filesystem_cause() {
        use std::error::Error as _;
        use std::os::unix::fs::PermissionsExt as _;

        let (dir, context) = workspace();
        let protected = path_of(&dir, "protected");
        std::fs::create_dir(&protected).expect("fixture directory");
        let target = protected.join("original.txt");
        std::fs::write(&target, "original\n").expect("seed");
        let permissions = std::fs::metadata(&protected)
            .expect("metadata")
            .permissions();
        std::fs::set_permissions(&protected, std::fs::Permissions::from_mode(0o500))
            .expect("deny directory writes");

        let direct_write = std::fs::write(protected.join("new.txt"), "fixture");
        let tool_write = WriteFile.call(
            &json!({ "path": "protected/original.txt", "content": "replacement\n" }),
            &context,
        );
        // Restore permissions before asserting so fixture cleanup can succeed.
        std::fs::set_permissions(&protected, permissions).expect("restore permissions");

        let io_error = direct_write.expect_err("filesystem must deny the fixture write");
        assert_eq!(io_error.kind(), std::io::ErrorKind::PermissionDenied);
        let os_code = io_error.raw_os_error();
        assert!(os_code.is_some());
        let converted = rune_core::error::RuneError::from(io_error);
        let err = tool_write.expect_err("file tool must report the filesystem failure");
        for error in [&converted, &err, &err.clone()] {
            assert_eq!(error.code(), ErrorCode::PermissionDenied);
            assert_eq!(
                serde_json::to_value(error.code()).expect("JSON code"),
                "permission_denied"
            );
            let source = error
                .source()
                .expect("filesystem cause")
                .downcast_ref::<std::io::Error>()
                .expect("typed filesystem cause");
            assert_eq!(source.kind(), std::io::ErrorKind::PermissionDenied);
            assert_eq!(source.raw_os_error(), os_code);
        }
        assert!(err.message().contains("protected"));
        assert!(err.detail().observed.is_some());
        assert_eq!(
            std::fs::read(&target).expect("read preimage"),
            b"original\n"
        );
        assert_eq!(std::fs::read_dir(&protected).expect("entries").count(), 1);
    }

    #[test]
    fn a_write_keeps_crlf_endings() {
        let (dir, context) = workspace();
        WriteFile
            .call(
                &json!({ "path": "dos.txt", "content": "a\r\nb\r\n" }),
                &context,
            )
            .expect("call");
        assert_eq!(
            std::fs::read(path_of(&dir, "dos.txt")).expect("read"),
            b"a\r\nb\r\n"
        );
    }

    #[cfg(windows)]
    #[test]
    fn overwriting_a_file_named_in_another_case_keeps_its_name() {
        let (dir, context) = workspace();
        std::fs::write(path_of(&dir, "Notes.md"), "old\n").expect("seed");
        WriteFile
            .call(&json!({ "path": "NOTES.MD", "content": "new\n" }), &context)
            .expect("call");
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .expect("list")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(names, ["Notes.md"]);
        assert_eq!(
            std::fs::read_to_string(path_of(&dir, "Notes.md")).expect("read"),
            "new\n"
        );
    }

    #[test]
    fn a_missing_argument_is_named_in_the_error() {
        let (_dir, context) = workspace();
        let err = WriteFile
            .call(&json!({ "path": "one.txt" }), &context)
            .expect_err("missing");
        assert_eq!(err.code(), ErrorCode::MissingField);
        assert!(err.message().contains("write_file arguments.content"));
        WriteFile
            .validate(&json!({ "path": "one.txt" }))
            .expect_err("invalid");
    }

    #[test]
    fn a_non_string_argument_is_refused() {
        let (_dir, context) = workspace();
        let err = WriteFile
            .call(&json!({ "path": "one.txt", "content": 7 }), &context)
            .expect_err("invalid");
        assert_eq!(err.code(), ErrorCode::InvalidField);
    }

    #[test]
    fn an_absolute_path_inside_the_workspace_is_used_as_written() {
        let (dir, context) = workspace();
        let other = dir.path().join("elsewhere.txt");
        let raw = other.to_str().expect("utf8").to_owned();
        WriteFile
            .call(&json!({ "path": raw, "content": "x" }), &context)
            .expect("call");
        assert_eq!(std::fs::read(&other).expect("read"), b"x");
    }

    #[test]
    fn a_path_outside_every_root_is_refused_and_nothing_is_written() {
        let (dir, context) = workspace();
        let outside = tempfile::TempDir::new().expect("temp dir");
        let absolute = outside.path().join("dotfile");
        let escape = format!(
            "../{}/escaped.txt",
            outside
                .path()
                .file_name()
                .and_then(|name| name.to_str())
                .expect("a name")
        );
        for raw in [absolute.to_str().expect("utf8").to_owned(), escape] {
            let err = WriteFile
                .call(&json!({ "path": raw, "content": "x" }), &context)
                .expect_err("refused");
            assert_eq!(err.code(), ErrorCode::PathOutsideWorkspace, "{raw}");
        }
        assert!(!absolute.exists());
        assert!(!outside.path().join("escaped.txt").exists());
        assert!(dir.path().exists());
    }

    #[test]
    fn a_path_outside_every_root_is_written_when_external_access_is_granted() {
        let (_dir, context) = workspace();
        let outside = tempfile::TempDir::new().expect("temp dir");
        let target = outside.path().join("granted.txt");
        WriteFile
            .call(
                &json!({ "path": target.to_str().expect("utf8"), "content": "x" }),
                &context.with_external_access(true),
            )
            .expect("call");
        assert_eq!(std::fs::read(&target).expect("read"), b"x");
    }

    #[cfg(unix)]
    #[test]
    fn a_write_through_a_linked_directory_that_leads_outside_is_refused() {
        let (dir, context) = workspace();
        let outside = tempfile::TempDir::new().expect("temp dir");
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).expect("symlink");
        for raw in ["link/new.txt", "link/nested/new.txt"] {
            let err = WriteFile
                .call(&json!({ "path": raw, "content": "x" }), &context)
                .expect_err("refused");
            assert_eq!(err.code(), ErrorCode::PathOutsideWorkspace, "{raw}");
        }
        assert!(!outside.path().join("new.txt").exists());
        assert!(!outside.path().join("nested").exists());
    }

    #[test]
    fn write_file_refuses_a_parent_escape() {
        // The parent is a folder of its own, so a file of that name left by
        // anything else cannot be mistaken for an escape.
        let parent = tempfile::TempDir::new().expect("temp dir");
        let workspace = parent.path().join("workspace");
        std::fs::create_dir(&workspace).expect("workspace");
        let context =
            ExecutionContext::new(Utf8PathBuf::from_path_buf(workspace).expect("utf8 path"));
        let err = WriteFile
            .call(&json!({ "path": "../x", "content": "x" }), &context)
            .expect_err("refused");
        assert_eq!(err.code(), ErrorCode::PathOutsideWorkspace);
        assert!(!parent.path().join("x").exists());
    }

    #[cfg(unix)]
    #[test]
    fn write_file_refuses_a_symlink_out() {
        let (dir, context) = workspace();
        let outside = tempfile::TempDir::new().expect("temp dir");
        let target = outside.path().join("target.txt");
        std::fs::write(&target, "outside\n").expect("target");
        std::os::unix::fs::symlink(&target, dir.path().join("linked.txt")).expect("symlink");
        let err = WriteFile
            .call(&json!({ "path": "linked.txt", "content": "x" }), &context)
            .expect_err("refused");
        assert_eq!(err.code(), ErrorCode::PathOutsideWorkspace);
        assert_eq!(std::fs::read(&target).expect("read"), b"outside\n");
    }

    #[test]
    fn the_permission_target_is_the_supplied_path() {
        let target = WriteFile.permission_target(&json!({ "path": "src/lib.rs" }));
        assert_eq!(target.as_deref(), Some("src/lib.rs"));
        assert_eq!(WriteFile.activity(), Activity::Write);
        assert!(!WriteFile.is_read_only());
    }

    #[test]
    fn a_cancelled_call_does_nothing() {
        let (dir, context) = workspace();
        context.cancellation().cancel();
        let err = WriteFile
            .call(&json!({ "path": "one.txt", "content": "x" }), &context)
            .expect_err("cancelled");
        assert_eq!(err.code(), ErrorCode::Cancelled);
        assert!(!path_of(&dir, "one.txt").exists());
    }
}

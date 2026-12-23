//! Lines that are not for the model alone: `!` runs a command and `#` keeps a
//! note.

use std::fmt::Write as _;

use camino::{Utf8Path, Utf8PathBuf};
use rune_agent::turn::{self, Event, Host};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_policy::decision::Outcome;
use rune_tools::contract::{ExecutionContext, ToolOutput};

use super::{SessionHost, lock_value};

impl SessionHost {
    /// Takes the commands the user ran since the last prompt as one block to
    /// put before it, or `None` when there were none.
    pub(super) fn take_user_shell(&self) -> Option<String> {
        let blocks = std::mem::take(&mut *lock_value(&self.user_shell));
        (!blocks.is_empty()).then(|| {
            rune_core::secrets::mask_message(self.context.workspace(), &blocks.join("\n\n"))
        })
    }

    /// Runs a command the user typed through the same policy and tool as the
    /// model's commands, and, with `carry`, keeps what it printed for the next
    /// prompt.
    pub(super) fn run_user_shell(&self, command: &str, carry: bool) {
        let arguments = serde_json::json!({ "action": "run", "command": command });
        // The user typed this command, so that is what a reviewer is told.
        self.review
            .begin_turn(&format!("Run this command: {command}"));
        let call = turn::PreparedCall {
            id: String::from("user-shell"),
            name: String::from("shell"),
            arguments: arguments.to_string(),
        };
        self.approvals
            .typed_command
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let (outcome, reason) = self.decide_with_arguments("shell", Some(command), &arguments);
        self.approvals
            .typed_command
            .store(false, std::sync::atomic::Ordering::Relaxed);
        match outcome {
            Outcome::Allow => {}
            Outcome::Deny => {
                self.emit(Event::ToolDenied { call, reason });
                return;
            }
            Outcome::Ask => {
                self.emit(Event::ToolDenied {
                    call,
                    reason: format!("{reason}; nothing in this session could approve it"),
                });
                return;
            }
        }
        self.emit(Event::ToolStarted {
            call: call.clone(),
            activity: rune_tools::Activity::Execute,
        });
        let started = std::time::Instant::now();
        let (output, ran) = match self.execute("shell", &arguments) {
            Ok(output) => (output, true),
            Err(err) if err.code() == ErrorCode::Cancelled => {
                (ToolOutput::failure("interrupted"), false)
            }
            Err(err) => (ToolOutput::from_error(&err), false),
        };
        self.emit(Event::ToolFinished {
            call,
            output: output.clone(),
            elapsed: started.elapsed(),
        });
        if ran && carry {
            lock_value(&self.user_shell).push(user_shell_block(command, &output));
        }
    }
}

/// Output bytes of a command the user ran that the next prompt carries.
const USER_SHELL_TAIL_BYTES: usize = 4_096;

/// Describes a command the user ran for the model: the command, the end of
/// what it printed, and how it exited.
fn user_shell_block(command: &str, output: &ToolOutput) -> String {
    let mut lines: Vec<&str> = output.text.lines().collect();
    if lines
        .first()
        .is_some_and(|line| line.strip_prefix("$ ") == Some(command))
    {
        lines.remove(0);
    }
    let state = lines
        .last()
        .filter(|line| line.starts_with('[') && line.ends_with(']'))
        .map(|line| (*line).to_owned());
    if state.is_some() {
        lines.pop();
    }
    let status = match output.check.as_ref().and_then(|check| check.exit_code) {
        Some(code) => format!("[exit {code}]"),
        None => state.unwrap_or_else(|| String::from("[no exit status]")),
    };
    let body = lines.join("\n");
    let mut block = format!("The user ran a command in the workspace:\n$ {command}\n");
    if body.len() > USER_SHELL_TAIL_BYTES {
        let mut start = body.len().saturating_sub(USER_SHELL_TAIL_BYTES);
        while !body.is_char_boundary(start) {
            start = start.saturating_add(1);
        }
        let _ = writeln!(block, "[... {start} bytes left out]");
        block.push_str(&body[start..]);
        block.push('\n');
    } else if !body.is_empty() {
        block.push_str(&body);
        block.push('\n');
    }
    block.push_str(&status);
    block
}

/// Appends `- {note}` to the workspace `AGENTS.md`, creating it with a heading
/// when missing, and returns the file written.
///
/// The path is resolved inside the workspace alone, so a link that leads out
/// of it is refused rather than followed.
pub(super) fn append_memory_note(workspace: &Utf8Path, note: &str) -> Result<Utf8PathBuf> {
    let context = ExecutionContext::new(workspace.to_owned());
    let path = rune_tools::resolve(&context, "AGENTS.md")?.path;
    let mut text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::from("# Notes\n\n"),
        Err(err) => {
            return Err(RuneError::new(
                ErrorCode::IoFailure,
                format!("could not read {path}: {err}"),
            ));
        }
    };
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    let _ = writeln!(text, "- {note}");
    std::fs::write(&path, text).map_err(|err| {
        RuneError::new(
            ErrorCode::IoFailure,
            format!("could not write {path}: {err}"),
        )
    })?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::test_support::test_host;

    fn exited(text: String, code: i32) -> ToolOutput {
        let mut output = if code == 0 {
            ToolOutput::success(text)
        } else {
            ToolOutput::failure(text)
        };
        output.check = Some(rune_tools::contract::CheckRun {
            exit_code: Some(code),
            ..rune_tools::contract::CheckRun::default()
        });
        output
    }

    #[test]
    fn user_shell_blocks_prefix_the_next_prompt() {
        let host = test_host();
        assert_eq!(host.take_user_shell(), None);
        let first = exited("$ echo one\none\n[exited with status 0]\n".to_owned(), 0);
        let long = "x".repeat(5_000);
        let second = exited(format!("$ make\n{long}\n[exited with status 2]\n"), 2);
        lock_value(&host.user_shell).push(user_shell_block("echo one", &first));
        lock_value(&host.user_shell).push(user_shell_block("make", &second));

        let prefix = host.take_user_shell().expect("two blocks");
        assert_eq!(
            prefix,
            format!(
                "The user ran a command in the workspace:\n$ echo one\none\n[exit 0]\n\n\
                 The user ran a command in the workspace:\n$ make\n\
                 [... 904 bytes left out]\n{}\n[exit 2]",
                "x".repeat(USER_SHELL_TAIL_BYTES)
            )
        );
        assert_eq!(host.take_user_shell(), None, "a block rides on one prompt");
    }

    #[test]
    fn memory_line_appends_a_bullet() {
        let root = tempfile::tempdir().expect("tempdir");
        let workspace = Utf8PathBuf::from_path_buf(root.path().to_owned()).expect("utf8");
        let file = workspace.join("AGENTS.md");

        let written = append_memory_note(&workspace, "always use tabs").expect("created");
        assert_eq!(
            std::fs::read_to_string(&written).expect("read"),
            "# Notes\n\n- always use tabs\n"
        );

        std::fs::write(&file, "# Rules\n\nkeep it short").expect("write");
        append_memory_note(&workspace, "small commits").expect("appended");
        assert_eq!(
            std::fs::read_to_string(&file).expect("read"),
            "# Rules\n\nkeep it short\n- small commits\n"
        );

        append_memory_note(&workspace, "no emojis").expect("appended");
        assert_eq!(
            std::fs::read_to_string(&file).expect("read"),
            "# Rules\n\nkeep it short\n- small commits\n- no emojis\n"
        );

        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().expect("tempdir");
            let target = outside.path().join("AGENTS.md");
            std::fs::write(&target, "outside\n").expect("write");
            std::fs::remove_file(&file).expect("remove");
            std::os::unix::fs::symlink(&target, &file).expect("link");
            let err = append_memory_note(&workspace, "leak").expect_err("refused");
            assert_eq!(err.code(), ErrorCode::PathOutsideWorkspace);
            assert_eq!(std::fs::read_to_string(&target).expect("read"), "outside\n");
        }
    }
}

//! Lines that are not for the model alone: `!` runs a command and `#` keeps a
//! note.

use std::fmt::Write as _;
use std::io::Write as _;

use camino::{Utf8Path, Utf8PathBuf};
use rune_agent::history::History;
use rune_agent::turn::{self, Event, Host};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_policy::decision::Outcome;
use rune_term::transcript::{self, Entry};
use rune_tools::contract::{ExecutionContext, ToolOutput};

use super::calls::{TYPED, printed_lines};
use super::commands::Step;
use super::line::{Conversation, Keys};
use super::pickers::confirm_choice;
use super::screen::{LockedSink, flush_lines};
use super::turns::{Runs, close_turn, run_accessible, run_steerable};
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
    fn run_user_shell(&self, command: &str, carry: bool) {
        let arguments = serde_json::json!({ "action": "run", "command": command });
        // The user typed this command, so that is what a reviewer is told.
        self.review
            .begin_turn(&format!("Run this command: {command}"));
        let call = turn::PreparedCall {
            id: TYPED.to_owned(),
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
                self.commit_lines(&self.stopped_rows());
                return;
            }
            Err(err) => (ToolOutput::from_error(&err), false),
        };
        self.emit(Event::ToolFinished {
            call,
            output: output.clone(),
            elapsed: started.elapsed(),
        });
        self.commit_lines(&typed_output(&output));
        if ran && carry {
            lock_value(&self.user_shell).push(user_shell_block(command, &output));
        }
    }
}

/// Lines of what a typed command printed that are shown.
const TYPED_OUTPUT_LINES: usize = 40;

/// What a typed command printed, as the user sees it under the command: the end
/// of it, where the outcome is.
pub(super) fn typed_output(output: &ToolOutput) -> Vec<String> {
    let printed = match output.full_text.as_deref().map(printed_lines) {
        Some(whole) if !whole.is_empty() => whole,
        _ => printed_lines(&output.text),
    };
    let left_out = printed.len().saturating_sub(TYPED_OUTPUT_LINES);
    let mut rows = Vec::new();
    if left_out > 0 {
        rows.push(format!("  [{left_out} earlier lines left out]"));
    }
    rows.extend(
        printed
            .iter()
            .skip(left_out)
            .map(|line| format!("  {}", transcript::sanitize(line))),
    );
    rows
}

/// Output bytes of a command the user ran that the next prompt carries.
const USER_SHELL_TAIL_BYTES: usize = 4_096;

impl Conversation<'_> {
    /// Runs a command the user typed; with `carry` the model reads what it said.
    pub(super) fn shell_line(
        &mut self,
        command: &str,
        carry: bool,
        sink: &mut LockedSink,
        keys: &mut Keys<'_>,
    ) -> Result<Step> {
        let host = self.host;
        if command.is_empty() {
            let usage = if carry {
                "usage: !<command>"
            } else {
                "usage: !!<command>"
            };
            flush_lines(host, sink, &[String::from(usage)])?;
            return Ok(Step::Continue);
        }
        let shown = format!("{} {command}", if carry { "!" } else { "!!" });
        let echo = host.echo_rows(&shown);
        let (prompt_row, caret) = host.idle_prompt();
        let painted = host.paint(&echo, None, &prompt_row, &[], caret)?;
        sink.write_all(&painted)?;
        sink.flush()?;
        host.transcript
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Entry::user(shown));
        let job = |_: &mut History| {
            host.run_user_shell(command, carry);
            host.files.note_change();
            Ok(())
        };
        let steered = if let Some(input) = keys.lines.as_deref_mut() {
            run_accessible(self.history, host, input, job)
        } else {
            run_steerable(
                self.history,
                host,
                keys.reader,
                keys.gesture,
                &Runs::Other(""),
                job,
            )
        };
        host.clear_events();
        let mut lines: Vec<String> = steered.diagnostic.into_iter().collect();
        if let Err(err) = &steered.outcome {
            lines.push(err.message().to_owned());
        }
        close_turn(
            host,
            sink,
            keys.reader,
            &lines,
            None,
            &steered.unsent,
            steered.interrupted || steered.failed,
        )?;
        Ok(Step::Continue)
    }

    /// Adds a note to the project's instruction file, once the user agrees.
    pub(super) fn note_line(
        &mut self,
        note: &str,
        sink: &mut LockedSink,
        keys: &mut Keys<'_>,
    ) -> Result<Step> {
        let (host, config) = (self.host, self.config);
        if note.is_empty() {
            flush_lines(host, sink, &[String::from("usage: # <note>")])?;
            return Ok(Step::Continue);
        }
        flush_lines(host, sink, &[format!("add to AGENTS.md: - {note}")])?;
        let question = "add to AGENTS.md? y/n";
        let confirmed = if let Some(input) = keys.lines.as_deref_mut() {
            host.show(&transcript::append_lines(&transcript::accessible_lines(&[
                Entry::notice(question),
            ])));
            input.next_line()?.is_some_and(|line| {
                let line = line.trim();
                line.eq_ignore_ascii_case("y") || line.eq_ignore_ascii_case("yes")
            })
        } else {
            confirm_choice(keys.reader, host, &sink.stream, question)?
        };
        let reply = if confirmed {
            match append_memory_note(&config.workspace, note) {
                Ok(path) => {
                    host.queue_update(format!("The user added a note to AGENTS.md: {note}"));
                    host.prefix.opening.watched().refresh(&path);
                    String::from("added to AGENTS.md")
                }
                Err(err) => err.message().to_owned(),
            }
        } else {
            String::from("AGENTS.md unchanged")
        };
        flush_lines(host, sink, &[reply])?;
        Ok(Step::Continue)
    }
}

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
    let mut block = format!("{RAN_A_COMMAND}$ {command}\n");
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

/// Begins the block of each command the user ran.
const RAN_A_COMMAND: &str = "The user ran a command in the workspace:\n";

/// The commands in a note made of [`user_shell_block`]s, with what each
/// printed. Empty for any other note.
pub(super) fn typed_commands(note: &str) -> Vec<(String, ToolOutput)> {
    note.split(RAN_A_COMMAND)
        .skip(usize::from(note.starts_with(RAN_A_COMMAND)))
        .filter_map(|block| {
            let block = block.trim_end();
            let command = block.lines().next()?.strip_prefix("$ ")?;
            let output = if block.ends_with("\n[exit 0]") {
                ToolOutput::success(block)
            } else {
                ToolOutput::failure(block)
            };
            Some((command.to_owned(), output))
        })
        .collect()
}

/// Appends `- {note}` to the workspace `AGENTS.md`, creating it with a heading
/// when missing, and returns the file written.
///
/// The path is resolved inside the workspace alone, so a link that leads out
/// of it is refused rather than followed.
fn append_memory_note(workspace: &Utf8Path, note: &str) -> Result<Utf8PathBuf> {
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
    fn a_typed_command_shows_the_end_of_what_it_printed() {
        let short = exited("$ echo one\none\n\n[exited with status 0]\n".to_owned(), 0);
        assert_eq!(typed_output(&short), ["  one"]);
        let failed = exited(
            "$ x\nx: \u{1b}[31mnot found\n[exited with status 127]\n".to_owned(),
            127,
        );
        assert_eq!(typed_output(&failed), ["  x: not found"]);
        let quiet = exited("$ true\n[exited with status 0]\n".to_owned(), 0);
        assert!(typed_output(&quiet).is_empty());
        let refused = ToolOutput::failure("refused by policy");
        assert!(typed_output(&refused).is_empty());

        let all = (1..=100)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut long = exited("$ seq\ncut\n[exited with status 0]\n".to_owned(), 0);
        long.full_text = Some(format!("$ seq\n{all}\n[exited with status 0]\n"));
        let rows = typed_output(&long);
        assert_eq!(rows.len(), 41);
        assert_eq!(rows[0], "  [60 earlier lines left out]");
        assert_eq!(
            (rows[1].as_str(), rows[40].as_str()),
            ("  line 61", "  line 100")
        );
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

//! Taking a conversation out of a session: `/copy` and `/export`.

use std::fmt::Write as _;

use camino::Utf8Path;
use rune_agent::history::History;
use rune_core::error::Result;

use super::line::Conversation;
use super::text::error_note;
use super::{SessionHost, lock_value};

impl Conversation<'_> {
    /// `/copy`: puts a reply, a block of code or the whole conversation on the
    /// clipboard, and says what happened.
    pub(super) fn copy(&self, arguments: &str) -> String {
        let (host, recorder) = (self.host, self.recorder);
        // The reply is read from the conversation rather than
        // from the screen, because what is on screen has been
        // wrapped and styled and is no longer the text.
        let title = recorder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .title();
        copy_command(host, arguments, last_reply(self.history), || {
            let written = lock_value(recorder).conversation()?;
            Ok(export_markdown(
                title.as_deref(),
                &host.session_id_name(),
                written.turns(),
            ))
        })
    }

    /// `/export`: writes the conversation to a file, and says where.
    pub(super) fn export(&self, arguments: &str) -> String {
        let (host, config, recorder) = (self.host, self.config, self.recorder);
        let recorder = recorder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        export_command(
            arguments,
            &config.workspace,
            &host.session_id_name(),
            |format| match format {
                ExportFormat::Markdown => Ok(export_markdown(
                    recorder.title().as_deref(),
                    &host.session_id_name(),
                    recorder.conversation()?.turns(),
                )
                .into_bytes()),
                ExportFormat::Html => recorder.export_html().map(String::into_bytes),
                ExportFormat::Jsonl => {
                    let mut bytes = Vec::new();
                    recorder.export_jsonl(&mut bytes)?;
                    Ok(bytes)
                }
            },
        )
    }
}

/// Returns the model's most recent reply, as plain text.
///
/// Read from the conversation rather than from the screen: what is on screen has
/// been wrapped, indented, and styled, so copying it would paste back the
/// renderer's layout rather than what the model said.
#[must_use]
pub(super) fn last_reply(history: &History) -> Option<String> {
    history
        .turns()
        .iter()
        .rev()
        .find(|turn| turn.role == rune_net::message::Role::Assistant)
        .map(|turn| {
            // Only text parts are copied. A tool call carries arguments the user
            // did not write and cannot use, so including it would paste JSON
            // into whatever they are working on.
            turn.parts
                .iter()
                .filter_map(|part| match part {
                    rune_net::message::ContentPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<&str>>()
                .join("")
        })
        .filter(|reply| !reply.trim().is_empty())
}

/// What `/copy` takes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CopyRequest {
    /// The last reply.
    Reply,
    /// A fenced code block of the last reply: the last one, or the n-th.
    Code(Option<usize>),
    /// The whole conversation as Markdown.
    All,
}

/// The usage line of `/copy`.
const COPY_USAGE: &str = "usage: /copy [code [n]|all]";

/// Reads `/copy`'s arguments.
fn parse_copy(arguments: &str) -> Option<CopyRequest> {
    let words: Vec<&str> = arguments.split_whitespace().collect();
    match words.as_slice() {
        [] => Some(CopyRequest::Reply),
        ["all"] => Some(CopyRequest::All),
        ["code"] => Some(CopyRequest::Code(None)),
        ["code", number] => number
            .parse::<usize>()
            .ok()
            .filter(|number| *number > 0)
            .map(|number| CopyRequest::Code(Some(number))),
        _ => None,
    }
}

/// The bodies of the fenced code blocks in `text`, in order. A fence is three
/// or more backticks or tildes; it closes on the same character repeated at
/// least as often. An unclosed block runs to the end.
fn code_blocks(text: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut open: Option<(char, usize, Vec<&str>)> = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        let fence = trimmed
            .chars()
            .next()
            .filter(|ch| matches!(ch, '`' | '~'))
            .map(|ch| (ch, trimmed.chars().take_while(|next| *next == ch).count()))
            .filter(|(_, count)| *count >= 3);
        match (&mut open, fence) {
            (None, Some((ch, count))) => open = Some((ch, count, Vec::new())),
            (Some((ch, count, body)), Some((close, length)))
                if close == *ch
                    && length >= *count
                    && trimmed.trim_start_matches(close).trim().is_empty() =>
            {
                blocks.push(body.join("\n"));
                open = None;
            }
            (Some((_, _, body)), _) => body.push(line),
            (None, None) => {}
        }
    }
    if let Some((_, _, body)) = open {
        blocks.push(body.join("\n"));
    }
    blocks
}

/// The conversation for a `/copy` that does not take it.
pub(super) fn no_conversation() -> Result<String> {
    Ok(String::new())
}

/// Runs `/copy`: picks the text, copies it and says how, or why not.
pub(super) fn copy_command(
    host: &SessionHost,
    arguments: &str,
    reply: Option<String>,
    conversation: impl FnOnce() -> Result<String>,
) -> String {
    let Some(request) = parse_copy(arguments) else {
        return COPY_USAGE.to_owned();
    };
    let text = match request {
        CopyRequest::All => match conversation() {
            Ok(text) => text,
            Err(err) => return error_note(&err),
        },
        CopyRequest::Reply | CopyRequest::Code(_) => {
            let Some(reply) = reply else {
                return "there is no reply to copy yet".to_owned();
            };
            match request {
                CopyRequest::Code(which) => {
                    let blocks = code_blocks(&reply);
                    let chosen = match which {
                        None => blocks.last(),
                        Some(number) => blocks.get(number.saturating_sub(1)),
                    };
                    match chosen {
                        Some(block) => block.clone(),
                        None if blocks.is_empty() => {
                            return "the last reply has no code block".to_owned();
                        }
                        None => {
                            return format!("the last reply has {} code block(s)", blocks.len());
                        }
                    }
                }
                _ => reply,
            }
        }
    };
    match crate::clipboard::copy(&text, &host.caps, &mut |bytes| host.show(bytes)) {
        Ok(path) => format!(
            "copied {} characters via {}",
            text.chars().count(),
            path.label()
        ),
        Err(err) => error_note(&err),
    }
}

/// The part of a call's arguments a one-line summary names.
pub(crate) fn call_subject(arguments: &str) -> String {
    let value: serde_json::Value = serde_json::from_str(arguments).unwrap_or_default();
    ["path", "command", "pattern", "url", "query", "source"]
        .iter()
        .find_map(|key| value.get(*key).and_then(serde_json::Value::as_str))
        .unwrap_or_default()
        .to_owned()
}

/// The conversation as Markdown: `# {title}`, then a `## You` or `## Rune`
/// section per message. Each tool call is one line under the reply that
/// made it, with the first line of its result; reasoning is left out.
pub(super) fn export_markdown(
    title: Option<&str>,
    session_id: &str,
    turns: &[rune_agent::history::Turn],
) -> String {
    use rune_net::message::{ContentPart, Role};
    let mut results: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for turn in turns {
        for part in &turn.parts {
            if let ContentPart::ToolResult { id, content, .. } = part {
                let first = content
                    .lines()
                    .find(|line| !line.trim().is_empty())
                    .unwrap_or_default();
                let first: String = first.chars().take(120).collect();
                results.insert(id.to_string(), first);
            }
        }
    }
    let mut out = format!(
        "# {}\n",
        title.map_or_else(|| format!("Rune session {session_id}"), str::to_owned)
    );
    for turn in turns {
        match turn.role {
            Role::User => {
                let text: String = turn
                    .parts
                    .iter()
                    .filter_map(|part| match part {
                        ContentPart::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                if !text.trim().is_empty() {
                    let _ = write!(out, "\n## You\n\n{}\n", text.trim_end());
                }
            }
            Role::Assistant => {
                let _ = write!(out, "\n## Rune\n\n");
                for part in &turn.parts {
                    match part {
                        ContentPart::Text { text } if !text.trim().is_empty() => {
                            let _ = writeln!(out, "{}\n", text.trim_end());
                        }
                        ContentPart::ToolCall {
                            id,
                            name,
                            arguments,
                        } => {
                            let subject = call_subject(arguments);
                            let result = results.get(&id.to_string()).cloned().unwrap_or_default();
                            let line = [name.as_str(), subject.as_str()]
                                .iter()
                                .filter(|part| !part.is_empty())
                                .copied()
                                .collect::<Vec<_>>()
                                .join(" ");
                            let _ = writeln!(out, "- {line}: {result}");
                        }
                        _ => {}
                    }
                }
            }
            Role::System | Role::Tool => {}
        }
    }
    out
}

/// What `/export` writes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ExportFormat {
    /// The conversation as Markdown.
    Markdown,
    /// The event log as JSON lines.
    Jsonl,
    /// The session as one self-contained HTML page.
    Html,
}

/// Runs `/export [html] [path] [--json | --html]`: writes the conversation as
/// Markdown, the event log as JSON lines, or the session as one HTML page, to
/// a new file in the workspace. A path ending in `.html` also picks HTML.
pub(super) fn export_command(
    arguments: &str,
    workspace: &Utf8Path,
    session_id: &str,
    saved: impl FnOnce(ExportFormat) -> Result<Vec<u8>>,
) -> String {
    const USAGE: &str = "usage: /export [html] [path] [--json | --html]";
    let mut format = None;
    let mut named = None;
    for (index, word) in arguments.split_whitespace().enumerate() {
        let chosen = match word {
            "--json" => Some(ExportFormat::Jsonl),
            "--html" => Some(ExportFormat::Html),
            "html" if index == 0 => Some(ExportFormat::Html),
            _ => None,
        };
        match chosen {
            Some(chosen) if format.is_none_or(|format| format == chosen) => format = Some(chosen),
            Some(_) => return USAGE.to_owned(),
            None if named.is_none() => named = Some(word),
            None => return USAGE.to_owned(),
        }
    }
    let format = format.unwrap_or_else(|| {
        let html = named.is_some_and(|name| {
            Utf8Path::new(name)
                .extension()
                .is_some_and(|extension| matches!(extension, "html" | "htm"))
        });
        if html {
            ExportFormat::Html
        } else {
            ExportFormat::Markdown
        }
    });
    let extension = match format {
        ExportFormat::Markdown => "md",
        ExportFormat::Jsonl => "jsonl",
        ExportFormat::Html => "html",
    };
    let path = named.map_or_else(
        || workspace.join(format!("rune-session-{session_id}.{extension}")),
        |name| {
            let name = Utf8Path::new(name);
            if name.is_absolute() {
                name.to_path_buf()
            } else {
                workspace.join(name)
            }
        },
    );
    // Named as the user would type it: relative inside the workspace.
    let shown = path
        .strip_prefix(workspace)
        .map_or_else(|_| path.to_string(), ToString::to_string);
    if path.exists() {
        return format!("{shown} exists; name another file");
    }
    let bytes = match saved(format) {
        Ok(bytes) => bytes,
        Err(err) => return error_note(&err),
    };
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .and_then(|mut file| {
            use std::io::Write as _;
            file.write_all(&bytes)
        });
    match written {
        Ok(()) => format!("wrote {shown} ({} bytes)", bytes.len()),
        Err(err) => format!("could not write {shown}: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use camino::Utf8PathBuf;

    use super::*;
    use crate::session::test_support::test_host;

    #[test]
    fn code_blocks_are_found_by_fence() {
        let text = "intro\n```rust\nfn a() {}\n```\nmiddle\n~~~~\nb\n```\nnot a close\n~~~~\n````\nc\n````\n";
        assert_eq!(code_blocks(text), ["fn a() {}", "b\n```\nnot a close", "c"]);
        assert!(code_blocks("no code here").is_empty());
        assert_eq!(code_blocks("```\nunclosed"), ["unclosed"]);
    }

    #[test]
    fn copy_arguments_parse() {
        assert_eq!(parse_copy(""), Some(CopyRequest::Reply));
        assert_eq!(parse_copy("all"), Some(CopyRequest::All));
        assert_eq!(parse_copy("code"), Some(CopyRequest::Code(None)));
        assert_eq!(parse_copy("code 2"), Some(CopyRequest::Code(Some(2))));
        for bad in ["code 0", "code x", "code 1 2", "everything"] {
            assert_eq!(parse_copy(bad), None, "{bad}");
        }
        let host = test_host();
        assert_eq!(
            copy_command(&host, "code 0", None, no_conversation),
            COPY_USAGE
        );
        assert_eq!(
            copy_command(&host, "", None, no_conversation),
            "there is no reply to copy yet"
        );
        assert_eq!(
            copy_command(&host, "code", Some("plain".to_owned()), no_conversation),
            "the last reply has no code block"
        );
        assert_eq!(
            copy_command(
                &host,
                "code 3",
                Some("```\na\n```\n```\nb\n```".to_owned()),
                no_conversation
            ),
            "the last reply has 2 code block(s)"
        );
    }

    #[test]
    fn export_markdown_summarises_tools_in_one_line() {
        use rune_net::message::ContentPart;
        let mut history = History::new();
        history.push_user("read the notes");
        history.push_assistant(vec![
            ContentPart::Reasoning {
                text: "SECRET THOUGHT".to_owned(),
            },
            ContentPart::Text {
                text: "Reading.".to_owned(),
            },
            ContentPart::ToolCall {
                id: rune_core::id::ToolCallId::new("call-1").expect("tool id"),
                name: "read_file".to_owned(),
                arguments: r#"{"path":"notes.md"}"#.to_owned(),
            },
        ]);
        history.push_tool_results(vec![ContentPart::ToolResult {
            id: rune_core::id::ToolCallId::new("call-1").expect("tool id"),
            name: "read_file".to_owned(),
            content: format!("first line\n{}", "x".repeat(10)),
            is_error: false,
        }]);
        let markdown = export_markdown(Some("Notes"), "abc", history.turns());
        assert!(markdown.starts_with("# Notes\n"), "{markdown}");
        assert!(markdown.contains("## You\n\nread the notes"), "{markdown}");
        assert!(markdown.contains("## Rune\n\nReading."), "{markdown}");
        assert!(
            markdown.contains("- read_file notes.md: first line\n"),
            "{markdown}"
        );
        assert!(!markdown.contains("SECRET THOUGHT"), "{markdown}");
        assert!(export_markdown(None, "abc", &[]).starts_with("# Rune session abc"));
    }

    #[test]
    fn export_picks_html_by_word_flag_or_extension() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
        let run = |arguments: &str| {
            let mut asked = None;
            let note = export_command(arguments, &root, "abc", |format| {
                asked = Some(format);
                Ok(b"<!doctype html>".to_vec())
            });
            (note, asked)
        };
        let (note, asked) = run("html");
        assert_eq!(asked, Some(ExportFormat::Html), "{note}");
        assert!(note.starts_with("wrote rune-session-abc.html ("), "{note}");
        assert_eq!(
            std::fs::read_to_string(root.join("rune-session-abc.html")).expect("page"),
            "<!doctype html>"
        );
        let (note, asked) = run("html page.html");
        assert_eq!(asked, Some(ExportFormat::Html), "{note}");
        assert!(note.starts_with("wrote page.html"), "{note}");
        assert_eq!(run("other.htm").1, Some(ExportFormat::Html));
        assert_eq!(run("third.txt --html").1, Some(ExportFormat::Html));
        assert_eq!(run("log.jsonl --json").1, Some(ExportFormat::Jsonl));
        let (note, asked) = run("notes.md");
        assert_eq!(asked, Some(ExportFormat::Markdown), "{note}");
        assert!(note.starts_with("wrote notes.md"), "{note}");
        for wrong in ["--json --html", "a.html b.html", "html --json"] {
            let (note, asked) = run(wrong);
            assert_eq!(asked, None, "{wrong}");
            assert!(note.starts_with("usage: /export"), "{wrong}: {note}");
        }
    }

    #[test]
    fn the_last_reply_is_read_from_the_conversation_not_the_screen() {
        let mut history = History::new();
        history.push_user("do a thing");
        assert_eq!(last_reply(&history), None, "a user turn is not a reply");
        history.push_assistant(vec![rune_net::message::ContentPart::Text {
            text: "done".to_owned(),
        }]);
        assert_eq!(last_reply(&history).as_deref(), Some("done"));
    }

    #[test]
    fn the_last_reply_is_the_most_recent_one() {
        let mut history = History::new();
        for text in ["first", "second"] {
            history.push_assistant(vec![rune_net::message::ContentPart::Text {
                text: text.to_owned(),
            }]);
        }
        assert_eq!(last_reply(&history).as_deref(), Some("second"));
    }

    #[test]
    fn a_reply_holds_no_tool_call_arguments() {
        // A tool call carries JSON the user never wrote, so copying it would
        // paste an argument list into whatever they are working on.
        let mut history = History::new();
        history.push_assistant(vec![
            rune_net::message::ContentPart::Text {
                text: "looking".to_owned(),
            },
            rune_net::message::ContentPart::ToolCall {
                id: rune_core::id::ToolCallId::new("c1").expect("id"),
                name: "shell".to_owned(),
                arguments: "{\"command\":\"rm -rf /\"}".to_owned(),
            },
        ]);
        let reply = last_reply(&history).expect("a reply");
        assert_eq!(reply, "looking");
        assert!(!reply.contains("rm -rf"), "{reply}");
    }
}

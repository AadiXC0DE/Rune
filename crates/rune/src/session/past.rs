//! A saved session as it was seen: what each side said and what the tools did,
//! read from its log and drawn with the rows of a live turn.
//!
//! The log says who wrote what, so a note of Rune is never taken for the words
//! of the user, and what only the model was told is not shown at all.

use rune_agent::turn::{self, PreparedCall};
use rune_session::event::{NotePlacement, RestoreDirection, SessionEvent};
use rune_session::store::SessionState;
use rune_term::transcript::Entry;
use rune_tools::contract::{CheckRun, ToolOutput};

use super::SessionHost;
use super::approval::{denial_of, is_users_own};
use super::calls::{HeldRow, held_lines};
use super::screen::RowKind;
use super::text::shorten;
use super::typed::{typed_commands, typed_output};

/// One thing that happened in a saved session.
#[derive(Clone, Debug)]
pub(super) enum Past {
    /// Something that was said, or a note of Rune.
    Said(Entry),
    /// A call and what came of it.
    Did {
        call: PreparedCall,
        output: Box<ToolOutput>,
        /// Whether the user typed the command after `!`.
        typed: bool,
    },
}

/// Reads what happened in a session, in the order it was seen.
pub(super) fn read(state: &SessionState) -> Vec<Past> {
    use rune_net::message::{ContentPart, Message};

    let mut past: Vec<Past> = Vec::new();
    // Where the newest message of the user is, for what was seen before it.
    let mut asked = None;
    // Whether a response was saved whole, so the text and the calls recorded
    // beside it are not told again.
    let mut whole = false;
    // What each turn was asked, to say which one was undone.
    let mut turns: rune_core::SortedMap<u64, String> = rune_core::SortedMap::new();
    let call = |id: &str, name: &str, arguments: &str| Past::Did {
        call: PreparedCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments: arguments.to_owned(),
        },
        // Until its result is read.
        output: Box::new(ToolOutput::failure("interrupted")),
        typed: false,
    };
    for frame in rune_session::replay::replay_events(&state.events) {
        match &frame.event {
            SessionEvent::UserMessage { text } => {
                whole = false;
                // Logs of earlier versions hold notes among the messages.
                if turn::is_harness_note(text) {
                    past.extend(note(text));
                } else {
                    asked = Some(past.len());
                    past.push(Past::Said(Entry::user(text.clone())));
                }
            }
            SessionEvent::Typed { text } => {
                if let Some(Past::Said(entry)) = asked.and_then(|at| past.get_mut(at)) {
                    entry.text.clone_from(text);
                }
            }
            SessionEvent::HarnessNote {
                placement: NotePlacement::PromptPrefix,
                text,
                ..
            } => {
                if let Some(at) = asked {
                    let typed = typed_commands(text);
                    asked = Some(at.saturating_add(typed.len().saturating_mul(2)));
                    let seen = typed.into_iter().flat_map(|(command, output)| {
                        let arguments = serde_json::json!({ "action": "run", "command": command });
                        [
                            Past::Said(Entry::user(format!("! {command}"))),
                            Past::Did {
                                call: PreparedCall {
                                    id: super::calls::TYPED.to_owned(),
                                    name: "shell".to_owned(),
                                    arguments: arguments.to_string(),
                                },
                                output: Box::new(with_exit(output)),
                                typed: true,
                            },
                        ]
                    });
                    past.splice(at..at, seen);
                }
            }
            SessionEvent::HarnessNote {
                placement: NotePlacement::UserTurn | NotePlacement::UserPart,
                text,
                ..
            } => past.extend(note(text)),
            SessionEvent::AssistantContent { message } => {
                let Ok(message) = serde_json::from_str::<Message>(message) else {
                    continue;
                };
                whole = true;
                for part in &message.parts {
                    match part {
                        ContentPart::Text { text } if !text.trim().is_empty() => {
                            past.push(Past::Said(Entry::assistant(text.clone())));
                        }
                        ContentPart::Reasoning { text } if !text.trim().is_empty() => {
                            past.push(Past::Said(Entry::reasoning(text.clone())));
                        }
                        ContentPart::ToolCall {
                            id,
                            name,
                            arguments,
                        } => past.push(call(id.as_str(), name, arguments)),
                        _ => {}
                    }
                }
            }
            SessionEvent::AssistantMessage { text, .. } if !whole && !text.trim().is_empty() => {
                past.push(Past::Said(Entry::assistant(text.clone())));
            }
            SessionEvent::ToolCall {
                call_id,
                name,
                arguments,
            } if !whole => past.push(call(call_id, name, arguments)),
            SessionEvent::ToolCallRepaired { call_id, to, .. } => {
                if let Some((call, _)) = called(&mut past, call_id) {
                    call.name.clone_from(to);
                }
            }
            SessionEvent::ToolResult {
                call_id,
                ok,
                output,
            } => {
                // What the model says after a result is new.
                whole = false;
                if let Some((call, result)) = called(&mut past, call_id) {
                    let text = output.clone();
                    *result = with_exit(if *ok {
                        ToolOutput::success(text)
                    } else {
                        ToolOutput::failure(text)
                    });
                    if *ok {
                        result.diff = recorded_change(&call.name, &call.arguments, output);
                    }
                }
            }
            SessionEvent::TurnInterrupted { .. } | SessionEvent::TurnCancelled { .. } => {
                past.push(Past::Said(Entry::notice("interrupted")));
            }
            SessionEvent::TurnFailed { message, .. } => {
                past.push(Past::Said(Entry::error(message.clone(), None)));
            }
            SessionEvent::TurnStarted { turn } => {
                if let Some(Past::Said(entry)) = asked.and_then(|at| past.get(at)) {
                    turns.insert(*turn, entry.text.clone());
                }
            }
            SessionEvent::Restored {
                turn, direction, ..
            } => past.push(Past::Said(Entry::notice(stepped(
                *direction,
                *turn,
                turns.get(turn).map(String::as_str),
            )))),
            SessionEvent::Checkpoint { .. } | SessionEvent::Compaction { .. } => {
                past.push(Past::Said(Entry::notice(COMPACTED)));
            }
            _ => {}
        }
    }
    past
}

/// Says where the files went back, or forward again, so that a change above does not
/// look as if it stood. `asked` is what the turn was asked.
fn stepped(direction: RestoreDirection, turn: u64, asked: Option<&str>) -> String {
    /// The most columns of the message.
    const ASKED: usize = 40;
    let asked = asked.map_or_else(
        || format!("turn {turn}"),
        |asked| {
            let line = asked.split_whitespace().collect::<Vec<_>>().join(" ");
            format!("\"{}\"", shorten(&line, ASKED, true))
        },
    );
    match direction {
        RestoreDirection::Redo => format!("redone: the files went forward to after {asked}"),
        RestoreDirection::Undo | RestoreDirection::Turn => {
            format!("undone: the files went back to before {asked}")
        }
    }
}

/// Said where the conversation was shortened for the model.
const COMPACTED: &str = "compacted the turns above for the model";

/// The newest call with this id, and its result.
fn called<'a>(
    past: &'a mut [Past],
    id: &str,
) -> Option<(&'a mut PreparedCall, &'a mut ToolOutput)> {
    past.iter_mut().rev().find_map(|item| match item {
        Past::Did { call, output, .. } if call.id == id => Some((call, &mut **output)),
        _ => None,
    })
}

/// What was seen of a note to the model, if anything.
fn note(text: &str) -> Option<Past> {
    if let Some(shown) = turn::note_shown(text) {
        return Some(Past::Said(Entry::notice(shown)));
    }
    if crate::continue_turn::is_note(text) {
        return Some(Past::Said(Entry::notice(super::saved::CONTINUING_TURN)));
    }
    let (who, result) = text.strip_prefix("<child_result ")?.split_once(">\n")?;
    let who = who.split('"').nth(1).unwrap_or("child");
    let result = result.strip_suffix("\n</child_result>").unwrap_or(result);
    Some(Past::Did {
        call: PreparedCall {
            id: String::new(),
            name: "subagent".to_owned(),
            arguments: "{}".to_owned(),
        },
        output: Box::new(ToolOutput::success(format!("child {who}: {result}"))),
        typed: false,
    })
}

/// Gives a result the exit status its last line tells.
fn with_exit(mut output: ToolOutput) -> ToolOutput {
    let code = output.text.lines().rev().find_map(|line| {
        let state = line.strip_prefix('[')?.strip_suffix(']')?;
        let code = state
            .strip_prefix("exited with status ")
            .or_else(|| state.strip_prefix("exit "))?;
        code.parse().ok()
    });
    if let Some(exit_code) = code {
        output.check = Some(CheckRun {
            exit_code: Some(exit_code),
            ..CheckRun::default()
        });
    }
    output
}

/// The change a call that worked made, as far as its arguments tell it: what an
/// edit replaced, all of a new file and the lines of a patch, each after `- ` or
/// `+ `. What an overwritten file held is not recorded.
pub(crate) fn recorded_change(name: &str, arguments: &str, result: &str) -> Option<String> {
    let arguments: serde_json::Value = serde_json::from_str(arguments).ok()?;
    let field = |name: &str| arguments.get(name).and_then(serde_json::Value::as_str);
    let pairs = match name {
        "edit_file" => rune_tools::preview::edit_pairs(&arguments),
        "write_file" if result.contains("(new file, ") => {
            vec![(String::new(), field("content")?.to_owned())]
        }
        "apply_patch" => {
            rune_tools::preview::patch_pairs(&rune_tools::apply_patch::parse(field("input")?).ok()?)
        }
        _ => return None,
    };
    let mut lines = Vec::new();
    for (old, new) in &pairs {
        let mut old: Vec<&str> = old.lines().collect();
        let mut new: Vec<&str> = new.lines().collect();
        while old.last().is_some_and(|line| new.last() == Some(line)) {
            old.pop();
            new.pop();
        }
        let both = old.iter().zip(&new);
        let same = both.take_while(|(old, new)| old == new).count();
        lines.extend(old.iter().skip(same).map(|line| format!("- {line}")));
        lines.extend(new.iter().skip(same).map(|line| format!("+ {line}")));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// The same as the transcript viewer keeps it, with arguments and results whole.
pub(super) fn entries(past: &[Past]) -> Vec<Entry> {
    past.iter()
        .flat_map(|item| match item {
            Past::Said(entry) => vec![entry.clone()],
            Past::Did { call, output, .. } => vec![
                Entry::tool(format!("{} {}", call.name, call.arguments)),
                Entry::tool(format!(
                    "{}{}:\n{}",
                    call.name,
                    if output.is_error { " (error)" } else { "" },
                    output.text
                )),
            ],
        })
        .collect()
}

/// Why a call was not allowed, with the file of a patch it was about.
fn refusal<'a>(name: &str, text: &'a str) -> Option<(&'a str, Option<&'a str>)> {
    if let Some(reason) = text.strip_prefix(&format!("`{name}` was refused by policy: ")) {
        return Some((reason, None));
    }
    let (what, reason) = text.split_once(" was not approved: ")?;
    let path = what
        .strip_prefix("patch path `")
        .and_then(|path| path.strip_suffix('`'));
    let known = matches!(
        what,
        "private-network access" | "running outside the sandbox"
    );
    // What else was not approved is told by the row of the call.
    (is_users_own(reason) && (known || path.is_some())).then_some((reason, path))
}

impl SessionHost {
    /// The rows a saved session is shown with: those its turns had while they
    /// ran.
    pub(super) fn past_rows(&self, past: &[Past]) -> Vec<String> {
        let mut rows = Vec::new();
        let mut held: Vec<HeldRow> = Vec::new();
        // The plan as it was told last.
        let mut plan = None;
        for item in past {
            if let Past::Did { call, output, .. } = item
                && let Some(row) = self.held_row(call, output, std::time::Duration::ZERO)
            {
                held.push(row);
                continue;
            }
            rows.extend(self.spaced(RowKind::Tool, &held_lines(self, &std::mem::take(&mut held))));
            match item {
                Past::Said(entry) => {
                    let reasoning = entry.speaker == rune_term::transcript::Speaker::Reasoning;
                    // How long it thought is not recorded.
                    if !reasoning || self.shows_reasoning() {
                        rows.extend(self.entry_rows(std::slice::from_ref(entry)));
                    }
                }
                Past::Did {
                    call,
                    output,
                    typed,
                } => {
                    rows.extend(self.call_rows(call, output, &mut plan));
                    if *typed {
                        rows.extend(typed_output(output));
                    }
                }
            }
        }
        rows.extend(self.spaced(RowKind::Tool, &held_lines(self, &held)));
        rows
    }

    /// The rows of one call of the past: its plan, why it was not allowed, or
    /// its row with what it changed.
    fn call_rows(
        &self,
        call: &PreparedCall,
        output: &ToolOutput,
        plan: &mut Option<rune_tools::PlanUpdate>,
    ) -> Vec<String> {
        if call.name == "update_plan"
            && !output.is_error
            && let Some(update) = serde_json::from_str(&call.arguments)
                .ok()
                .and_then(|arguments| rune_tools::update_plan::read(&arguments))
        {
            let before = plan.replace(update.clone());
            return self.plan_lines(before.as_ref(), &update);
        }
        if output.is_error
            && let Some((reason, path)) = refusal(&call.name, &output.text)
        {
            if is_users_own(reason) {
                let arguments = serde_json::from_str(&call.arguments).unwrap_or_default();
                let target = path.map(str::to_owned).or_else(|| {
                    turn::permission_target_for(&self.registry, &call.name, &arguments)
                });
                let said = denial_of(reason, &call.name, target.as_deref(), self.named());
                return said.map_or_else(Vec::new, |said| self.denial_rows(&said));
            }
            return self.refusal_rows(call, reason);
        }
        let lines = self.finished_lines(call, output, std::time::Duration::ZERO);
        self.spaced(RowKind::Tool, &lines)
    }
}

#[cfg(test)]
mod tests {
    use rune_core::error::ErrorCode;
    use rune_core::id::EventSeq;
    use rune_session::event::EventFrame;
    use rune_session::store::UsageTotal;

    use super::*;
    use crate::session::test_support::test_host;

    fn state(events: Vec<SessionEvent>) -> SessionState {
        let events = (1..).zip(events);
        SessionState {
            id: "pastsession1".parse().expect("id"),
            events: events
                .map(|(seq, event)| EventFrame::new(EventSeq(seq), seq, event))
                .collect(),
            turns: 1,
            usage: UsageTotal::default(),
            title: None,
            workspace: None,
            parent: None,
            truncated_at: None,
        }
    }

    fn rows(events: Vec<SessionEvent>) -> Vec<String> {
        let rows = test_host().past_rows(&read(&state(events)));
        rows.iter()
            .map(|row| {
                let plain = rune_term::transcript::sanitize(row);
                plain.split_whitespace().collect::<Vec<_>>().join(" ")
            })
            .filter(|row| !row.is_empty())
            .collect()
    }

    fn user(text: &str) -> SessionEvent {
        SessionEvent::UserMessage {
            text: text.to_owned(),
        }
    }

    fn note(text: &str) -> SessionEvent {
        SessionEvent::HarnessNote {
            at: 1,
            placement: NotePlacement::UserTurn,
            text: text.to_owned(),
        }
    }

    fn did(id: &str, name: &str, arguments: &str, ok: bool, output: &str) -> [SessionEvent; 2] {
        [
            SessionEvent::ToolCall {
                call_id: id.to_owned(),
                name: name.to_owned(),
                arguments: arguments.to_owned(),
            },
            SessionEvent::ToolResult {
                call_id: id.to_owned(),
                ok,
                output: output.to_owned(),
            },
        ]
    }

    #[test]
    fn calls_that_were_refused_or_never_ended_are_told_as_they_were() {
        let command = r#"{"action":"run","command":"ls"}"#;
        let mut events = vec![user("go")];
        for (id, reason) in [
            (
                "a",
                "ask: x; the user denied this command and said: use make",
            ),
            ("b", "deny: matched `shell ls` at the user layer"),
            ("c", "ask: x; approval was cancelled"),
        ] {
            let text = format!("`shell` was refused by policy: {reason}");
            events.extend(did(id, "shell", command, false, &text));
        }
        events.extend(
            did("d", "shell", command, true, "$ ls\nd")
                .into_iter()
                .take(1),
        );
        events.push(SessionEvent::TurnFailed {
            turn: 1,
            code: ErrorCode::Internal,
            message: "the stream closed".to_owned(),
        });
        assert_eq!(
            rows(events),
            [
                "\u{258c} go",
                "- not run: ls. You said: use make",
                "- not run: ls. Your rule `shell ls` forbids it",
                "\u{2717} ran ls",
                "interrupted",
                "error: the stream closed",
            ]
        );
    }

    #[test]
    fn a_denial_names_what_was_denied() {
        let denied = "; the user denied this";
        let patch = serde_json::json!({
            "input": "*** Begin Patch\n*** Update File: b.py\n@@\n-old\n+new\n*** End Patch"
        })
        .to_string();
        let long = format!(r#"{{"action":"run","command":"echo {}"}}"#, "x".repeat(400));
        let calls = [
            (
                "shell",
                r#"{"action":"run","command":"npm install left-pad"}"#,
                format!("`shell` was refused by policy: ask: x{denied} command"),
                "- not run: npm install left-pad",
            ),
            (
                "shell",
                r#"{"action":"run","command":"cd a\nrm b"}"#,
                format!("`shell` was refused by policy: ask: x{denied} command and said: no"),
                "- not run: cd a<0a>rm b. You said: no",
            ),
            (
                "edit_file",
                r#"{"path":"app.py","old_string":"a","new_string":"b"}"#,
                format!("`edit_file` was refused by policy: ask: x{denied} change"),
                "- not changed: app.py",
            ),
            (
                "apply_patch",
                &patch,
                format!("patch path `b.py` was not approved: ask: x{denied} change"),
                "- not changed: b.py",
            ),
            (
                "shell",
                r#"{"action":"run","command":"make"}"#,
                format!("running outside the sandbox was not approved: it can{denied} call"),
                "- not run: make",
            ),
            (
                "mcp_notes_add",
                "{}",
                format!("`mcp_notes_add` was refused by policy: ask: x{denied} call"),
                "- not done: mcp_notes_add",
            ),
        ];
        for (name, arguments, output, row) in calls {
            assert_eq!(
                rows(did("a", name, arguments, false, &output).into()),
                [row]
            );
        }
        let output = format!("`shell` was refused by policy: ask: x{denied} command");
        let shown = rows(did("a", "shell", &long, false, &output).into()).join("");
        assert!(shown.contains('\u{2026}') && shown.len() < 200, "{shown}");
    }

    #[test]
    fn only_what_was_seen_of_a_note_is_shown_and_never_as_the_users_words() {
        let shown = rows(vec![
            user("go"),
            // As a log of an earlier version keeps it.
            user("<harness_check>Finish the work.</harness_check>"),
            note("<harness_check>Your reply was cut.</harness_check>"),
            note("<child_result name=\"child-1\">\nFound it.\n</child_result>"),
            SessionEvent::HarnessNote {
                at: 0,
                placement: NotePlacement::PromptSuffix,
                text: "<context-update>\nnews\n</context-update>".to_owned(),
            },
            SessionEvent::AssistantMessage {
                turn: 1,
                text: "Done.".to_owned(),
            },
        ]);
        assert_eq!(
            shown,
            ["\u{258c} go", "\u{2713} subagent 1 Found it.", "Done."]
        );
    }

    #[test]
    fn a_change_is_drawn_as_far_as_the_record_tells_it() {
        let write = r#"{"path":"a.py","content":"one\ntwo\n"}"#;
        let patch = serde_json::json!({
            "input": "*** Begin Patch\n*** Update File: b.py\n@@\n same\n-old\n+new\n*** End Patch"
        })
        .to_string();
        let mut events = vec![user("go")];
        events.extend(did(
            "a",
            "write_file",
            write,
            true,
            "Wrote `a.py` (new file, 2 lines)",
        ));
        events.extend(did(
            "b",
            "write_file",
            write,
            true,
            "Wrote `a.py` (+2 -9, lines 1-2)",
        ));
        events.extend(did(
            "c",
            "apply_patch",
            &patch,
            true,
            "Updated 1 file:\nb.py (+1 -1)",
        ));
        assert_eq!(
            rows(events),
            [
                "\u{258c} go",
                "\u{2713} created a.py 2 lines",
                "+ one",
                "+ two",
                "\u{2713} wrote a.py +2 -9",
                "\u{2713} edited b.py Updated 1 file",
                "- old",
                "+ new",
            ]
        );
    }
}

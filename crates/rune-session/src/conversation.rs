//! A conversation as the event log keeps it: what each part of a turn is
//! written as, and the history those records rebuild.
//!
//! Every host that saves or reopens a session goes through here, so a session
//! one of them wrote reads the same in another.

use rune_agent::history::{History, JournalQueue, rewrite_call};
use rune_agent::turn::{JournalEntry, NotePlacement};
use rune_core::error::{ErrorCode, Result};
use rune_net::message::ContentPart;

use crate::event::{EventFrame, SessionEvent};

/// Begins the place of a message that was cut, where the identifier of a call stands
/// else. No provider's identifier has a colon at its end.
const MESSAGE_PLACE: &str = "message:";

/// The turn and the part a cut message was written for.
fn message_place(written: &str) -> Option<(usize, usize)> {
    let (turn, part) = written.strip_prefix(MESSAGE_PLACE)?.split_once(':')?;
    Some((turn.parse().ok()?, part.parse().ok()?))
}

/// Encodes a history change for the journal.
#[must_use]
pub fn journal_event(entry: &JournalEntry) -> SessionEvent {
    match entry.clone() {
        JournalEntry::Note {
            at,
            placement,
            text,
        } => SessionEvent::HarnessNote {
            at,
            placement: match placement {
                NotePlacement::PromptPrefix => crate::event::NotePlacement::PromptPrefix,
                NotePlacement::PromptSuffix => crate::event::NotePlacement::PromptSuffix,
                NotePlacement::UserPart => crate::event::NotePlacement::UserPart,
                NotePlacement::UserTurn => crate::event::NotePlacement::UserTurn,
                NotePlacement::AssistantTurn => crate::event::NotePlacement::AssistantTurn,
            },
            text,
        },
        JournalEntry::Checkpoint {
            at,
            through,
            message,
        } => SessionEvent::Checkpoint {
            at,
            through,
            message,
        },
        JournalEntry::ResultReplaced {
            at,
            call_id,
            content,
        } => SessionEvent::ResultReplaced {
            at,
            call_id,
            content,
        },
        // These two are written as the replacement of a result there is none of, which
        // versions that do not know of them read and pass over.
        JournalEntry::ReasoningDropped { at } => SessionEvent::ResultReplaced {
            at,
            call_id: String::new(),
            content: String::new(),
        },
        JournalEntry::MessageCut {
            at,
            turn,
            part,
            content,
        } => SessionEvent::ResultReplaced {
            at,
            call_id: format!("{MESSAGE_PLACE}{turn}:{part}"),
            content,
        },
        JournalEntry::Effort { at, effort } => SessionEvent::EffortSet { at, effort },
        JournalEntry::Repaired { repair, arguments } => SessionEvent::ToolCallRepaired {
            call_id: repair.id,
            from: repair.from,
            to: repair.to,
            repairs: repair.repairs,
            arguments,
        },
    }
}

/// Decodes a journaled history change; `None` for any other event.
#[must_use]
pub fn journal_entry(event: &SessionEvent) -> Option<JournalEntry> {
    match event.clone() {
        SessionEvent::HarnessNote {
            at,
            placement,
            text,
        } => Some(JournalEntry::Note {
            at,
            placement: match placement {
                crate::event::NotePlacement::PromptPrefix => NotePlacement::PromptPrefix,
                crate::event::NotePlacement::PromptSuffix => NotePlacement::PromptSuffix,
                crate::event::NotePlacement::UserPart => NotePlacement::UserPart,
                crate::event::NotePlacement::UserTurn => NotePlacement::UserTurn,
                crate::event::NotePlacement::AssistantTurn => NotePlacement::AssistantTurn,
            },
            text,
        }),
        SessionEvent::Checkpoint {
            at,
            through,
            message,
        } => Some(JournalEntry::Checkpoint {
            at,
            through,
            message,
        }),
        SessionEvent::ResultReplaced { at, call_id, .. } if call_id.is_empty() => {
            Some(JournalEntry::ReasoningDropped { at })
        }
        SessionEvent::ResultReplaced {
            at,
            call_id,
            content,
        } => Some(match message_place(&call_id) {
            Some((turn, part)) => JournalEntry::MessageCut {
                at,
                turn,
                part,
                content,
            },
            None => JournalEntry::ResultReplaced {
                at,
                call_id,
                content,
            },
        }),
        SessionEvent::EffortSet { at, effort } => Some(JournalEntry::Effort { at, effort }),
        _ => None,
    }
}

/// What a request used, or `None` when the provider reported no count. One count
/// without the other, as of a request that was cut off, is kept with none for
/// the other.
#[must_use]
pub fn usage_event(usage: &rune_net::stream::Usage) -> Option<SessionEvent> {
    (usage.input_tokens.is_some() || usage.output_tokens.is_some()).then(|| {
        SessionEvent::UsageRecorded {
            input_tokens: usage.input_tokens.unwrap_or(0),
            output_tokens: usage.output_tokens.unwrap_or(0),
        }
    })
}

/// Encodes one history message without flattening provider response boundaries.
///
/// `shown` turns the reply's text into what a reader of the log may be shown.
/// The content beside it keeps the reply as the provider wrote it.
///
/// # Errors
///
/// Fails when a message cannot be encoded.
pub fn message_events(
    message: &rune_agent::history::Turn,
    turn: u64,
    shown: impl Fn(&str) -> String,
) -> Result<Vec<SessionEvent>> {
    let mut events = Vec::new();
    if message.role == rune_net::message::Role::Assistant {
        events.push(SessionEvent::AssistantContent {
            message: serde_json::to_string(&rune_net::message::Message {
                role: message.role,
                parts: message.parts.clone(),
                replay: message.replay.clone(),
                origin: message.origin.clone(),
                effort: None,
            })?,
        });
        // The content above keeps the reply as the provider wrote it, for the
        // model; the message is the text the terminal showed, without
        // escape sequences or other control characters.
        let text = shown(&message.text());
        if !text.is_empty() {
            events.push(SessionEvent::AssistantMessage { turn, text });
        }
    } else if message.role == rune_net::message::Role::User {
        events.push(SessionEvent::UserMessage {
            text: message.text(),
        });
    }
    for part in &message.parts {
        match part {
            ContentPart::ToolCall {
                id,
                name,
                arguments,
            } => events.push(SessionEvent::ToolCall {
                call_id: id.to_string(),
                name: name.clone(),
                arguments: arguments.clone(),
            }),
            ContentPart::ToolResult {
                id,
                content,
                is_error,
                ..
            } => events.push(SessionEvent::ToolResult {
                call_id: id.to_string(),
                ok: !is_error,
                output: content.clone(),
            }),
            _ => {}
        }
    }
    Ok(events)
}

/// The result a replayed call is given when the log holds none for it.
///
/// Calls are written when their response arrives and results when their step
/// ends, so a call with no result may not have started, or may have finished
/// without its result being saved. The model is told to check rather than
/// assume either; nothing runs it again by itself.
pub const INTERRUPTED_CALL: &str = "interrupted: the run stopped before this call's result was saved, so it may not have run, or may have run in part or in full. Check its effects before running it again.";

/// Builds a conversation from a stored log.
#[must_use]
pub fn history_from_events(frames: &[EventFrame]) -> History {
    let mut history = History::new();
    let mut calls: Vec<ContentPart> = Vec::new();
    let mut results: Vec<ContentPart> = Vec::new();
    let mut assistant: Option<rune_net::message::Message> = None;
    let mut queue = JournalQueue::default();
    queue.apply_ready(&mut history);
    let mut unanswered = Unanswered::default();

    for frame in crate::replay::replay_events(frames) {
        if let Some(count) = unanswered.left_out(&frame.event) {
            history.truncate_to(history.len().saturating_sub(count));
        }
        if let Some(entry) = journal_entry(&frame.event) {
            queue.push(entry);
            queue.apply_ready(&mut history);
            continue;
        }
        match &frame.event {
            SessionEvent::ConstraintPinned { text } => {
                // Empty pins are refused at write time. Keep replay compatible
                // with a hand-edited log without changing its ordinary turns.
                let _ = history.pin_constraint(text.clone());
            }
            SessionEvent::UserMessage { text } => {
                flush(
                    &mut history,
                    &mut calls,
                    &mut results,
                    &mut assistant,
                    &mut queue,
                );
                history.push_user(text.clone());
                queue.apply_ready(&mut history);
            }
            SessionEvent::AssistantContent { message } => {
                flush(
                    &mut history,
                    &mut calls,
                    &mut results,
                    &mut assistant,
                    &mut queue,
                );
                assistant = serde_json::from_str(message).ok();
                if let Some(message) = &assistant {
                    calls.extend(
                        message
                            .parts
                            .iter()
                            .filter(|part| matches!(part, ContentPart::ToolCall { .. }))
                            .cloned(),
                    );
                }
            }
            // The message written with a saved response repeats its text. A
            // message after the response's results is new text, such as the
            // partial answer of a step that never finished.
            SessionEvent::AssistantMessage { .. } if assistant.is_some() && results.is_empty() => {}
            SessionEvent::AssistantMessage { text, .. } => {
                flush(
                    &mut history,
                    &mut calls,
                    &mut results,
                    &mut assistant,
                    &mut queue,
                );
                if !text.is_empty() {
                    history.push_assistant(vec![ContentPart::Text { text: text.clone() }]);
                    queue.apply_ready(&mut history);
                }
            }
            SessionEvent::ToolCall { .. } if assistant.is_some() && results.is_empty() => {}
            SessionEvent::ToolCall {
                call_id,
                name,
                arguments,
            } => {
                // A tool result run always follows the calls it answers, so a
                // new call closes the previous group.
                if !results.is_empty() {
                    flush(
                        &mut history,
                        &mut calls,
                        &mut results,
                        &mut assistant,
                        &mut queue,
                    );
                }
                if let Ok(id) = rune_core::id::ToolCallId::new(call_id.clone()) {
                    calls.push(ContentPart::ToolCall {
                        id,
                        name: name.clone(),
                        arguments: arguments.clone(),
                    });
                }
            }
            SessionEvent::ToolResult {
                call_id,
                ok,
                output,
            } => {
                if let Ok(id) = rune_core::id::ToolCallId::new(call_id.clone()) {
                    results.push(ContentPart::ToolResult {
                        id,
                        name: String::new(),
                        content: output.clone(),
                        is_error: !ok,
                    });
                }
            }
            // What was sent from then on, and what a signature of the answers that
            // follow stands for.
            SessionEvent::ToolCallRepaired {
                call_id,
                to,
                arguments: Some(arguments),
                ..
            } => {
                rewrite_call(&mut calls, call_id, to, arguments);
                match &mut assistant {
                    Some(message) => {
                        rewrite_call(&mut message.parts, call_id, to, arguments);
                    }
                    None if calls.is_empty() => {
                        history.rewrite_tool_call(call_id, to, arguments);
                    }
                    None => {}
                }
            }
            SessionEvent::Typed { .. }
            | SessionEvent::AssistantDelta { .. }
            | SessionEvent::AssistantReset { .. }
            | SessionEvent::TurnStarted { .. }
            | SessionEvent::TurnFinished { .. }
            | SessionEvent::Compaction { .. }
            | SessionEvent::UsageRecorded { .. }
            | SessionEvent::TitleSet { .. }
            | SessionEvent::ObjectiveSet { .. }
            | SessionEvent::ObjectiveBudgetSet { .. }
            | SessionEvent::ObjectiveTokensRecorded { .. }
            | SessionEvent::ModelSet(_)
            | SessionEvent::WorkspaceSet { .. }
            | SessionEvent::WorkspaceCheckpoint { .. }
            | SessionEvent::Restored { .. }
            | SessionEvent::ForkedFrom { .. }
            | SessionEvent::ChildOf { .. }
            | SessionEvent::TurnInterrupted { .. }
            | SessionEvent::TurnCancelled { .. }
            | SessionEvent::TurnFailed { .. }
            | SessionEvent::HarnessNote { .. }
            | SessionEvent::Checkpoint { .. }
            | SessionEvent::ResultReplaced { .. }
            | SessionEvent::EffortSet { .. }
            | SessionEvent::ToolCallRepaired { .. } => {}
        }
    }

    flush(
        &mut history,
        &mut calls,
        &mut results,
        &mut assistant,
        &mut queue,
    );
    queue.apply_ready(&mut history);
    mark_scoped_rules(&mut history);
    restore_record(&mut history, frames);
    history
}

/// The messages at the end of a conversation that nothing answered yet.
#[derive(Default)]
struct Unanswered {
    count: usize,
    /// Whether their turn runs: another message is then a correction of it.
    running: bool,
}

impl Unanswered {
    /// Takes an event into account, and returns how many messages it takes out of the
    /// conversation: those of a turn that failed because no request could carry them,
    /// as [`rune_agent::turn::run_turn`] leaves them out while it runs.
    fn left_out(&mut self, event: &SessionEvent) -> Option<usize> {
        match event {
            SessionEvent::UserMessage { .. } => {
                self.count = if self.running {
                    self.count.saturating_add(1)
                } else {
                    1
                };
            }
            SessionEvent::TurnStarted { .. } => {
                // The one before was cut off.
                if self.running {
                    self.count = self.count.min(1);
                }
                self.running = true;
            }
            SessionEvent::AssistantMessage { text, .. } if text.is_empty() => {}
            SessionEvent::AssistantMessage { .. }
            | SessionEvent::AssistantContent { .. }
            | SessionEvent::ToolCall { .. }
            | SessionEvent::ToolResult { .. } => self.count = 0,
            SessionEvent::TurnFailed { code, .. } => {
                self.running = false;
                if *code == ErrorCode::TooLarge && self.count > 0 {
                    return Some(std::mem::take(&mut self.count));
                }
            }
            SessionEvent::TurnFinished { .. } | SessionEvent::TurnCancelled { .. } => {
                self.running = false;
            }
            _ => {}
        }
        None
    }
}

/// Gives the history what the calls in the log did: the files read and changed,
/// the last checks and the plan. The next compaction tells the model of them, and
/// they would be lost with the process that ran the calls.
fn restore_record(history: &mut History, frames: &[EventFrame]) {
    let mut calls: std::collections::HashMap<&str, (&str, &str)> = std::collections::HashMap::new();
    for frame in frames {
        match &frame.event {
            SessionEvent::ToolCall {
                call_id,
                name,
                arguments,
            } => {
                calls.insert(call_id, (name, arguments));
            }
            SessionEvent::ToolCallRepaired {
                call_id,
                to,
                arguments: Some(arguments),
                ..
            } => {
                if let Some(call) = calls.get_mut(call_id.as_str()) {
                    *call = (to, arguments);
                }
            }
            SessionEvent::ToolResult {
                call_id,
                ok,
                output,
            } => {
                if let Some((name, arguments)) = calls.remove(call_id.as_str()) {
                    history.restore_call(name, arguments, *ok, output);
                }
            }
            _ => {}
        }
    }
}

/// Builds the conversation as it happened, for a person to read.
///
/// The model's history has a summary where a compaction was, receipts where
/// results were dropped, what the harness, a hook or a file added to a
/// message, and no message that was too long to send. Here every message, answer
/// and result stands as it was, and a message holds only the words of the person
/// who sent it.
#[must_use]
pub fn history_as_written(mut frames: Vec<EventFrame>) -> History {
    frames.retain(|frame| {
        journal_entry(&frame.event).is_none()
            && !matches!(frame.event, SessionEvent::TurnFailed { .. })
    });
    as_typed(&mut frames);
    history_from_events(&frames)
}

/// Puts what the person typed in the place of each message that was sent as
/// something else, such as the prompt a command stands for.
pub fn as_typed(frames: &mut [EventFrame]) {
    let mut sent = None;
    for index in 0..frames.len() {
        match &frames[index].event {
            SessionEvent::UserMessage { .. } => sent = Some(index),
            SessionEvent::Typed { text } => {
                let text = text.clone();
                if let Some(sent) = sent {
                    frames[sent].event = SessionEvent::UserMessage { text };
                }
            }
            _ => {}
        }
    }
}

/// Reverses the attribute escaping of a rendered instruction file's path.
fn unescape(value: &str) -> String {
    value
        .replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Marks every nested instruction file a rebuilt tool result carries as
/// delivered, so a resumed session does not send it twice.
fn mark_scoped_rules(history: &mut History) {
    const OPEN: &str = "<scoped-rules from=\"";
    let mut found = Vec::new();
    for turn in history.turns() {
        for part in &turn.parts {
            let ContentPart::ToolResult { content, .. } = part else {
                continue;
            };
            let mut rest = content.as_str();
            while let Some(start) = rest.find(OPEN) {
                rest = &rest[start.saturating_add(OPEN.len())..];
                let Some(end) = rest.find('"') else {
                    break;
                };
                found.push((format!("rules:{}", unescape(&rest[..end])), turn.seq));
                rest = &rest[end..];
            }
        }
    }
    for (key, seq) in found {
        history.mark_delivered(key, seq);
    }
}

/// Appends the pending calls, then the pending results.
///
/// A call with no result is given one saying it was interrupted. A turn's calls
/// are all written before any of its results, so a process that stopped between
/// the two leaves calls that were never answered, and a conversation holding
/// one is refused by every request that follows.
fn flush(
    history: &mut History,
    calls: &mut Vec<ContentPart>,
    results: &mut Vec<ContentPart>,
    assistant: &mut Option<rune_net::message::Message>,
    queue: &mut JournalQueue,
) {
    if !calls.is_empty() {
        // As it is done with an answer that arrives.
        rune_net::message::tell_apart(calls.iter_mut().filter_map(called));
        rune_net::message::tell_apart(results.iter_mut().filter_map(called));
        if let Some(message) = assistant {
            rune_net::message::tell_apart(message.parts.iter_mut().filter_map(called));
        }
        for call in calls.iter() {
            let ContentPart::ToolCall { id, name, .. } = call else {
                continue;
            };
            let answered = results.iter().any(
                |result| matches!(result, ContentPart::ToolResult { id: answered, .. } if answered == id),
            );
            if !answered {
                results.push(ContentPart::ToolResult {
                    id: id.clone(),
                    name: name.clone(),
                    content: INTERRUPTED_CALL.to_owned(),
                    is_error: true,
                });
            }
        }
        for result in results.iter_mut() {
            if let ContentPart::ToolResult { id, name, .. } = result
                && let Some(ContentPart::ToolCall { name: called, .. }) = calls.iter().find(
                    |call| matches!(call, ContentPart::ToolCall { id: called, .. } if called == id),
                )
            {
                name.clone_from(called);
            }
        }
        if assistant.is_none() {
            history.push_assistant(std::mem::take(calls));
            queue.apply_ready(history);
        } else {
            calls.clear();
        }
    }
    if let Some(message) = assistant.take() {
        history.push_assistant_with_replay(message.parts, message.replay, message.origin);
        queue.apply_ready(history);
    }
    if !results.is_empty() {
        history.push_tool_results(std::mem::take(results));
        queue.apply_ready(history);
    }
}

/// The identifier of a call or of its result.
fn called(part: &mut ContentPart) -> Option<&mut rune_core::id::ToolCallId> {
    match part {
        ContentPart::ToolCall { id, .. } | ContentPart::ToolResult { id, .. } => Some(id),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;

    /// What was said in a conversation, as `build` makes it of these events.
    fn said(events: &[SessionEvent], build: fn(&[EventFrame]) -> History) -> Vec<String> {
        let frames: Vec<EventFrame> = (1..)
            .zip(events)
            .map(|(seq, event)| EventFrame::new(rune_core::id::EventSeq(seq), seq, event.clone()))
            .collect();
        build(&frames)
            .turns()
            .iter()
            .map(rune_agent::history::Turn::text)
            .collect()
    }

    #[test]
    fn a_message_no_request_could_carry_is_no_part_of_the_conversation() {
        let user = |text: &str| SessionEvent::UserMessage {
            text: text.to_owned(),
        };
        let begins = |turn| SessionEvent::TurnStarted { turn };
        let fails = |turn, code| SessionEvent::TurnFailed {
            turn,
            code,
            message: String::new(),
        };
        let answer = |turn| SessionEvent::AssistantMessage {
            turn,
            text: "yes".to_owned(),
        };
        let mut events = vec![user("first"), begins(1), answer(1)];
        events.push(SessionEvent::TurnFinished { turn: 1 });
        // Not answered for another reason, so it stays.
        events.extend([user("no key"), begins(2)]);
        events.push(fails(2, ErrorCode::AuthenticationRequired));
        events.extend([user("a log"), begins(3), user("a correction")]);
        events.push(fails(3, ErrorCode::TooLarge));
        // One that was cut off and one that came after it.
        events.extend([user("cut off"), begins(4), user("a log"), begins(5)]);
        events.push(fails(5, ErrorCode::TooLarge));
        // An answer began, so what was asked is known.
        events.extend([user("asked"), begins(6), answer(6)]);
        events.push(fails(6, ErrorCode::TooLarge));
        assert_eq!(
            said(&events, history_from_events),
            ["first", "yes", "no key", "cut off", "asked", "yes"]
        );
        // A person still reads everything they wrote.
        let written = said(&events, |frames| history_as_written(frames.to_vec()));
        assert_eq!(written.iter().filter(|text| *text == "a log").count(), 2);
    }

    /// What a session did before it was left, as its log has it.
    #[test]
    fn a_session_opened_again_knows_its_plan_its_files_and_its_checks() {
        let plan = serde_json::json!({
            "version": 2, "explanation": null, "plan": [
                {"step": "write the parser", "status": "completed"},
                {"step": "write the printer", "status": "in_progress"},
            ],
        })
        .to_string();
        let calls = [
            ("read_file", r#"{"path": "notes.md"}"#, true, "1\tnotes"),
            ("update_plan", "{}", false, "not a plan"),
            ("update_plan", "{}", true, plan.as_str()),
            (
                "write_file",
                r#"{"path": "src/parse.rs", "content": "x"}"#,
                true,
                "Wrote `src/parse.rs`",
            ),
            (
                "edit_file",
                r#"{"path": "src/lost.rs", "old_string": "a", "new_string": "b"}"#,
                false,
                "no match",
            ),
            (
                "shell",
                r#"{"action": "run", "command": "cargo test"}"#,
                false,
                "$ cargo test\ntest result: FAILED. 2 passed; 1 failed; 0 ignored\n[exited with status 101]\n",
            ),
            (
                "shell",
                r#"{"action": "run", "command": "npm test"}"#,
                false,
                "`shell` was refused by policy: denied",
            ),
        ];
        let mut frames = Vec::new();
        let mut push = |event| {
            let seq = u64::try_from(frames.len()).expect("few") + 1;
            frames.push(EventFrame::new(rune_core::id::EventSeq(seq), seq, event));
        };
        push(SessionEvent::UserMessage {
            text: "go".to_owned(),
        });
        for (index, (name, arguments, ok, output)) in calls.into_iter().enumerate() {
            let call_id = format!("call-{index}");
            push(SessionEvent::ToolCall {
                call_id: call_id.clone(),
                name: name.to_owned(),
                arguments: arguments.to_owned(),
            });
            push(SessionEvent::ToolResult {
                call_id,
                ok,
                output: output.to_owned(),
            });
        }
        let history = history_from_events(&frames);
        assert_eq!(history.plan().version, 2);
        let facts = history.ledger().render(&history.plan(), &[]);
        for known in [
            "notes.md",
            "src/parse.rs",
            "cargo test",
            "101",
            "write the parser",
            "write the printer",
        ] {
            assert!(facts.contains(known), "{known}: {facts}");
        }
        for unknown in ["src/lost.rs", "npm test"] {
            assert!(!facts.contains(unknown), "{unknown}: {facts}");
        }
        // How many lines an edit changed is not in the log, so nothing is said of it.
        assert!(!facts.contains("+0 -0"), "{facts}");
    }
}

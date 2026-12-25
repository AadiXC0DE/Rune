//! Commands a saved session left running. They end with the program, and neither the
//! person nor the model has heard of it: the last word of each is that it still runs.

use rune_session::event::{EventFrame, SessionEvent};

/// A command that ended when its session was closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Left {
    /// The name the model knows it by.
    pub id: String,
    pub command: String,
}

impl Left {
    /// What the model is told of it. The words are what [`of`] knows the end of a
    /// command by, so it is told once.
    pub fn update(&self) -> String {
        format!(
            "Command session {} ended when this conversation was closed: `{}`. Start it again if \
             it is still needed.",
            self.id, self.command
        )
    }
}

/// The commands of a session whose record ends with them running, oldest first.
#[must_use]
pub fn of(events: &[EventFrame]) -> Vec<Left> {
    let mut calls: rune_core::SortedMap<&str, serde_json::Value> = rune_core::SortedMap::new();
    let mut running: Vec<Left> = Vec::new();
    for frame in events {
        let said = match &frame.event {
            SessionEvent::ToolCall {
                call_id,
                name,
                arguments,
            } if name == "shell" => {
                let arguments = serde_json::from_str(arguments).unwrap_or_default();
                calls.insert(call_id, arguments);
                continue;
            }
            SessionEvent::ToolResult {
                call_id, output, ..
            } => {
                let argument = |name: &str| calls.get(call_id.as_str())?.get(name)?.as_str();
                if argument("action") == Some("stop") {
                    let stopped = argument("session_id");
                    running.retain(|left| Some(left.id.as_str()) != stopped);
                } else if let (Some(id), Some(command)) = (started(output), argument("command")) {
                    running.push(Left {
                        id: id.to_owned(),
                        command: command.to_owned(),
                    });
                }
                output
            }
            SessionEvent::HarnessNote { text, .. } => text,
            _ => continue,
        };
        running.retain(|left| !said.contains(&format!("session {} ended", left.id)));
    }
    running
}

/// The name of the command a result says is still running.
fn started(output: &str) -> Option<&str> {
    let (_, state) = output.split_once("[still running after ")?;
    let (_, id) = state.split_once(" as session ")?;
    id.split_whitespace().next()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune_core::id::EventSeq;

    #[test]
    fn a_command_is_left_running_until_something_says_that_it_ended() {
        let call = |id: &str, arguments: &str| SessionEvent::ToolCall {
            call_id: id.to_owned(),
            name: "shell".to_owned(),
            arguments: arguments.to_owned(),
        };
        let result = |id: &str, output: &str| SessionEvent::ToolResult {
            call_id: id.to_owned(),
            ok: true,
            output: output.to_owned(),
        };
        let start = |name: &str| {
            [
                call(
                    name,
                    &format!(r#"{{"action":"run","command":"serve {name}"}}"#),
                ),
                result(
                    name,
                    &format!(
                        "$ serve {name}\n[still running after 1.5 s as session shell-{name} \
                         (process tree 7). Do not run the command again.]"
                    ),
                ),
            ]
        };
        let mut events: Vec<SessionEvent> =
            ["a", "b", "c", "d"].iter().flat_map(|n| start(n)).collect();
        let left = |events: &[SessionEvent]| -> Vec<String> {
            let frames: Vec<EventFrame> = (1..)
                .zip(events)
                .map(|(seq, event)| EventFrame::new(EventSeq(seq), seq, event.clone()))
                .collect();
            of(&frames).into_iter().map(|left| left.command).collect()
        };
        assert_eq!(left(&events), ["serve a", "serve b", "serve c", "serve d"]);
        events.extend([
            call("s", r#"{"action":"stop","session_id":"shell-a"}"#),
            result("s", "[stopped]"),
            call("i", r#"{"action":"interact","session_id":"shell-b"}"#),
            result("i", "bye\n[session shell-b ended: exit 0]"),
        ]);
        assert_eq!(left(&events), ["serve c", "serve d"]);
        let told = Left {
            id: "shell-c".to_owned(),
            command: "serve c".to_owned(),
        };
        events.push(SessionEvent::HarnessNote {
            at: 1,
            placement: rune_session::event::NotePlacement::PromptSuffix,
            text: told.update(),
        });
        assert_eq!(left(&events), ["serve d"]);
    }
}

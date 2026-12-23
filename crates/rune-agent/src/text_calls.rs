//! Tool calls a model wrote as text.
//!
//! A local server parses a model's tool call out of its output with a
//! template-specific parser. When the parser does not match the model, the call
//! comes back as plain text and the turn would end on it: the model asked for a
//! file to be read and nothing read it. When a response holds no structured
//! call, this module looks for the two forms open models commonly emit, and
//! turns a call into a structured one only when it names a tool that was
//! offered and its arguments are a JSON object:
//!
//! - a tagged object: `<tool_call>{"name": "...", "arguments": {...}}</tool_call>`;
//! - a function block: `<function=name>{...}</function>`, or the same block with
//!   `<parameter=key>value</parameter>` pairs in place of the object.
//!
//! Anything else stays text, so prose that only mentions a tool is left alone.

use rune_core::id::ToolCallId;
use rune_core::tool::ToolSpec;
use rune_net::stream::{FinishReason, ProviderEvent};
use rune_net::transport::StreamOutcome;

/// Most calls taken from one response.
const MAX_CALLS: usize = 16;

/// A call found in the text.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Found {
    name: String,
    arguments: String,
}

/// Turns tool calls written as text into structured calls, returning how many.
///
/// Does nothing when the response already holds a structured call or was cut
/// off. The recovered calls get identifiers of their own, the text they were
/// written in is removed, and the finish reason becomes a tool call, so the rest
/// of the turn treats them like any other call.
pub fn recover(outcome: &mut StreamOutcome, offered: &[ToolSpec]) -> usize {
    if outcome.interrupted
        || offered.is_empty()
        || outcome
            .events
            .iter()
            .any(|event| matches!(event, ProviderEvent::ToolCallStart { .. }))
    {
        return 0;
    }
    let text = outcome.text();
    let (remaining, found) = extract(&text, offered);
    if found.is_empty() {
        return 0;
    }
    // New ones each time: a result is found by the id of its call in the whole
    // conversation, not in one answer.
    let ids: Vec<ToolCallId> = found.iter().map(|_| ToolCallId::generate()).collect();
    let mut events: Vec<ProviderEvent> = Vec::with_capacity(outcome.events.len());
    let mut text_placed = false;
    for event in outcome.events.drain(..) {
        match event {
            // The text is replaced as a whole, at the place it began.
            ProviderEvent::TextDelta { .. } => {
                if !text_placed {
                    text_placed = true;
                    let kept = remaining.trim();
                    if !kept.is_empty() {
                        events.push(ProviderEvent::TextDelta {
                            delta: kept.to_owned(),
                        });
                    }
                }
            }
            ProviderEvent::Finish { .. } => {}
            other => events.push(other),
        }
    }
    for (id, call) in ids.into_iter().zip(&found) {
        events.push(ProviderEvent::ToolCallStart {
            id: id.clone(),
            name: call.name.clone(),
        });
        events.push(ProviderEvent::ToolCallEnd {
            id,
            arguments: call.arguments.clone(),
        });
    }
    events.push(ProviderEvent::Finish {
        reason: FinishReason::ToolCalls,
    });
    outcome.events = events;
    outcome.finish = Some(FinishReason::ToolCalls);
    found.len()
}

/// Returns the text with every recognized call removed, and the calls.
fn extract(text: &str, offered: &[ToolSpec]) -> (String, Vec<Found>) {
    let mut remaining = String::with_capacity(text.len());
    let mut found = Vec::new();
    let mut rest = text;
    while found.len() < MAX_CALLS {
        let tagged = rest.find("<tool_call>");
        let function = rest.find("<function=");
        let (start, kind) = match (tagged, function) {
            (Some(a), Some(b)) if a <= b => (a, Kind::Tagged),
            (Some(_), Some(b)) => (b, Kind::Function),
            (Some(a), None) => (a, Kind::Tagged),
            (None, Some(b)) => (b, Kind::Function),
            (None, None) => break,
        };
        let block = &rest[start..];
        let parsed = match kind {
            Kind::Tagged => tagged_call(block, offered),
            Kind::Function => function_call(block, offered),
        };
        if let Some((call, length)) = parsed {
            remaining.push_str(&rest[..start]);
            found.push(call);
            rest = &block[length..];
        } else {
            // Not a call: keep the opening as text and look past it.
            let skip = start.saturating_add(1);
            remaining.push_str(&rest[..skip]);
            rest = &rest[skip..];
        }
    }
    remaining.push_str(rest);
    (remaining, found)
}

#[derive(Clone, Copy)]
enum Kind {
    Tagged,
    Function,
}

/// Parses `<tool_call>{...}</tool_call>` at the start of `block`, returning the
/// call and the bytes it spans.
fn tagged_call(block: &str, offered: &[ToolSpec]) -> Option<(Found, usize)> {
    const OPEN: &str = "<tool_call>";
    const CLOSE: &str = "</tool_call>";
    let body_end = block.find(CLOSE)?;
    let body = block.get(OPEN.len()..body_end)?.trim();
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let name = value.get("name")?.as_str()?;
    let arguments = match value.get("arguments").or_else(|| value.get("parameters")) {
        Some(serde_json::Value::Object(map)) => serde_json::Value::Object(map.clone()),
        // Some templates encode the arguments as a JSON string.
        Some(serde_json::Value::String(raw)) => match serde_json::from_str(raw).ok()? {
            object @ serde_json::Value::Object(_) => object,
            _ => return None,
        },
        None => serde_json::Value::Object(serde_json::Map::new()),
        Some(_) => return None,
    };
    let call = known(name, &arguments, offered)?;
    Some((call, body_end.saturating_add(CLOSE.len())))
}

/// Parses `<function=name>...</function>` at the start of `block`.
fn function_call(block: &str, offered: &[ToolSpec]) -> Option<(Found, usize)> {
    const OPEN: &str = "<function=";
    const CLOSE: &str = "</function>";
    let name_end = block.find('>')?;
    let name = block.get(OPEN.len()..name_end)?.trim();
    let body_end = block.find(CLOSE)?;
    let body = block.get(name_end.saturating_add(1)..body_end)?.trim();
    let arguments = if body.starts_with('{') {
        match serde_json::from_str(body).ok()? {
            object @ serde_json::Value::Object(_) => object,
            _ => return None,
        }
    } else {
        parameters(body)?
    };
    let call = known(name, &arguments, offered)?;
    Some((call, body_end.saturating_add(CLOSE.len())))
}

/// Reads `<parameter=key>value</parameter>` pairs into an object. A value that
/// parses as JSON (a number, a boolean, an array) is kept as that value.
fn parameters(body: &str) -> Option<serde_json::Value> {
    const OPEN: &str = "<parameter=";
    const CLOSE: &str = "</parameter>";
    let mut map = serde_json::Map::new();
    let mut rest = body;
    loop {
        let rest_trimmed = rest.trim_start();
        if rest_trimmed.is_empty() {
            break;
        }
        let after = rest_trimmed.strip_prefix(OPEN)?;
        let key_end = after.find('>')?;
        let key = after.get(..key_end)?.trim();
        let value_start = key_end.saturating_add(1);
        let value_end = after.find(CLOSE)?;
        let raw = after.get(value_start..value_end)?;
        let raw = raw.strip_prefix('\n').unwrap_or(raw);
        let raw = raw.strip_suffix('\n').unwrap_or(raw);
        let value = match serde_json::from_str::<serde_json::Value>(raw) {
            Ok(
                parsed @ (serde_json::Value::Number(_)
                | serde_json::Value::Bool(_)
                | serde_json::Value::Array(_)
                | serde_json::Value::Object(_)),
            ) => parsed,
            _ => serde_json::Value::String(raw.to_owned()),
        };
        if key.is_empty() {
            return None;
        }
        map.insert(key.to_owned(), value);
        rest = after.get(value_end.saturating_add(CLOSE.len())..)?;
    }
    (!map.is_empty()).then_some(serde_json::Value::Object(map))
}

/// Returns the call when `name` is an offered tool.
fn known(name: &str, arguments: &serde_json::Value, offered: &[ToolSpec]) -> Option<Found> {
    offered.iter().any(|tool| tool.name == name).then(|| Found {
        name: name.to_owned(),
        arguments: arguments.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools() -> Vec<ToolSpec> {
        ["read_file", "shell"]
            .iter()
            .map(|name| ToolSpec {
                name: (*name).to_owned(),
                description: String::new(),
                input_schema: serde_json::json!({"type": "object"}),
            })
            .collect()
    }

    fn outcome(text: &str) -> StreamOutcome {
        StreamOutcome {
            events: vec![
                ProviderEvent::TextDelta {
                    delta: text.to_owned(),
                },
                ProviderEvent::Finish {
                    reason: FinishReason::Stop,
                },
            ],
            usage: rune_net::stream::Usage::default(),
            replay: None,
            origin: None,
            finish: Some(FinishReason::Stop),
            refusal: None,
            interrupted: false,
        }
    }

    #[test]
    fn a_tagged_call_becomes_a_structured_call() {
        let mut response = outcome(
            "I will read it.\n<tool_call>\n{\"name\": \"read_file\", \"arguments\": {\"path\": \"a.txt\"}}\n</tool_call>",
        );
        assert_eq!(recover(&mut response, &tools()), 1);
        assert_eq!(response.finish, Some(FinishReason::ToolCalls));
        assert_eq!(response.text(), "I will read it.");
        let calls = response.tool_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, "read_file");
        let arguments: serde_json::Value = serde_json::from_str(&calls[0].2).expect("JSON");
        assert_eq!(arguments, serde_json::json!({"path": "a.txt"}));
    }

    /// A result is shown, pruned and exported by the id of its call.
    #[test]
    fn calls_of_different_answers_have_different_ids() {
        let call =
            "<tool_call>{\"name\": \"read_file\", \"arguments\": {\"path\": \"a\"}}</tool_call>";
        let ids: std::collections::HashSet<String> = (0..2)
            .flat_map(|_| {
                let mut response = outcome(&format!("{call}\n{call}"));
                assert_eq!(recover(&mut response, &tools()), 2);
                response
                    .tool_calls()
                    .into_iter()
                    .map(|call| call.0)
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(ids.len(), 4, "{ids:?}");
    }

    #[test]
    fn arguments_given_as_a_string_are_read() {
        let mut response = outcome(
            "<tool_call>{\"name\": \"shell\", \"arguments\": \"{\\\"action\\\": \\\"run\\\", \\\"command\\\": \\\"ls\\\"}\"}</tool_call>",
        );
        assert_eq!(recover(&mut response, &tools()), 1);
        let arguments: serde_json::Value =
            serde_json::from_str(&response.tool_calls()[0].2).expect("JSON");
        assert_eq!(arguments["command"], "ls");
    }

    #[test]
    fn function_blocks_with_json_or_parameters_are_read() {
        let mut response = outcome(
            "<function=read_file>{\"path\": \"b.txt\"}</function>\n\
             <function=shell>\n<parameter=action>\nrun\n</parameter>\n<parameter=command>\ncargo test\n</parameter>\n<parameter=timeout_ms>\n60000\n</parameter>\n</function>",
        );
        assert_eq!(recover(&mut response, &tools()), 2);
        let calls = response.tool_calls();
        assert_eq!(calls[0].1, "read_file");
        let shell: serde_json::Value = serde_json::from_str(&calls[1].2).expect("JSON");
        assert_eq!(
            shell,
            serde_json::json!({"action": "run", "command": "cargo test", "timeout_ms": 60000})
        );
        assert_eq!(response.text(), "");
    }

    #[test]
    fn prose_unknown_tools_and_bad_json_stay_text() {
        for text in [
            "Use read_file to look at the file.",
            "<tool_call>{\"name\": \"delete_everything\", \"arguments\": {}}</tool_call>",
            "<tool_call>{not json}</tool_call>",
            "<tool_call>{\"name\": \"read_file\", \"arguments\": [1]}</tool_call>",
            "<function=read_file>no close tag",
            "Example: `<function=name>` is how some models write calls.",
        ] {
            let mut response = outcome(text);
            assert_eq!(recover(&mut response, &tools()), 0, "{text}");
            assert_eq!(response.text(), text);
            assert_eq!(response.finish, Some(FinishReason::Stop));
        }
    }

    #[test]
    fn a_response_with_a_real_call_or_a_cut_stream_is_left_alone() {
        let mut structured = outcome("<tool_call>{\"name\": \"read_file\"}</tool_call>");
        structured.events.insert(
            0,
            ProviderEvent::ToolCallStart {
                id: ToolCallId::new("c1").expect("id"),
                name: "shell".to_owned(),
            },
        );
        assert_eq!(recover(&mut structured, &tools()), 0);
        let mut cut = outcome("<tool_call>{\"name\": \"read_file\"}</tool_call>");
        cut.interrupted = true;
        assert_eq!(recover(&mut cut, &tools()), 0);
    }

    #[test]
    fn a_call_with_no_arguments_gets_an_empty_object() {
        let mut response = outcome("<tool_call>{\"name\": \"read_file\"}</tool_call>");
        assert_eq!(recover(&mut response, &tools()), 1);
        assert_eq!(response.tool_calls()[0].2, "{}");
    }
}

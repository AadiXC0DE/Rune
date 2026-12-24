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
//!   `<parameter=key>value</parameter>` pairs in place of the object, with or
//!   without the tag above around it.
//!
//! A model also writes these forms to show them: it explains a format, or
//! repeats what it read. A model stops after a call it makes, so one that is
//! followed by anything is shown, and so is one inside a code block. One that
//! could be either is for the caller to ask about.

use rune_core::id::ToolCallId;
use rune_core::tool::ToolSpec;
use rune_net::stream::{FinishReason, ProviderEvent};
use rune_net::transport::StreamOutcome;

/// Most calls taken from one response.
const MAX_CALLS: usize = 16;

const OPEN: &str = "<tool_call>";
const CLOSE: &str = "</tool_call>";
const FUNCTION: &str = "<function=";

/// How the identifier of a call taken from text begins.
pub const ID_PREFIX: &str = "text_";

/// A call found in the text.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Found {
    name: String,
    arguments: String,
}

/// The calls a response ends with, written as text.
#[derive(Debug)]
pub struct Written {
    /// The text without them.
    remaining: String,
    found: Vec<Found>,
    /// Each as it was written.
    blocks: Vec<String>,
    /// Whether what stands before them may introduce an example.
    pub unclear: bool,
}

/// Finds the calls a response ends with, when it holds no structured one and was
/// not cut off.
#[must_use]
pub fn find(outcome: &StreamOutcome, offered: &[ToolSpec]) -> Option<Written> {
    let structured = |event: &ProviderEvent| matches!(event, ProviderEvent::ToolCallStart { .. });
    if outcome.interrupted || offered.is_empty() || outcome.events.iter().any(structured) {
        return None;
    }
    extract(&outcome.text(), offered)
}

impl Written {
    /// Whether `said` holds one of these calls line for line, so that the model
    /// repeats what it was given.
    #[must_use]
    pub fn repeats(&self, said: &str) -> bool {
        said.contains('<')
            && self.blocks.iter().any(|block| {
                let mut lines = block.lines().map(str::trim).filter(|line| !line.is_empty());
                lines.all(|line| said.contains(line))
            })
    }

    /// Puts structured calls in their place, returning how many.
    ///
    /// They get identifiers of their own, the text they were written in is
    /// removed, and the finish reason becomes a tool call, so the rest of the
    /// turn treats them like any other call.
    pub fn apply(self, outcome: &mut StreamOutcome) -> usize {
        let mut events: Vec<ProviderEvent> = Vec::with_capacity(outcome.events.len());
        let mut text_placed = false;
        for event in outcome.events.drain(..) {
            match event {
                // The text is replaced as a whole, at the place it began.
                ProviderEvent::TextDelta { .. } => {
                    if !text_placed {
                        text_placed = true;
                        let kept = self.remaining.trim();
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
        for call in &self.found {
            // A new one each time: a result is found by the id of its call in
            // the whole conversation, not in one answer.
            let fresh = ToolCallId::generate();
            let named = fresh.as_str().replacen("call_", ID_PREFIX, 1);
            let id = ToolCallId::new(named).unwrap_or(fresh);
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
        self.found.len()
    }
}

/// Reads the calls `text` ends with, or nothing when it ends with anything else.
fn extract(text: &str, offered: &[ToolSpec]) -> Option<Written> {
    let mut written = Written {
        remaining: String::with_capacity(text.len()),
        found: Vec::new(),
        blocks: Vec::new(),
        unclear: false,
    };
    // The mark a code block was opened with.
    let mut fence: Option<&str> = None;
    let mut rest = text;
    while !rest.is_empty() {
        let end = rest
            .find('\n')
            .map_or(rest.len(), |at| at.saturating_add(1));
        let line = &rest[..end];
        let mark = fence_mark(line);
        if let Some(open) = fence {
            if mark.is_some_and(|mark| mark.starts_with(open) && line.trim().len() == mark.len()) {
                fence = None;
            }
        } else if mark.is_some() {
            fence = mark;
        } else if let Some(at) = [OPEN, FUNCTION]
            .iter()
            .filter_map(|tag| line.find(tag))
            .min()
            && let before = &line[..at]
            && !is_shown_after(before)
            && written.found.len() < MAX_CALLS
            && let Some((call, length)) = call_at(&rest[at..], offered)
        {
            written.remaining.push_str(before);
            if written.found.is_empty() {
                let said = written.remaining.trim_end();
                written.unclear = !before.trim().is_empty() || said.ends_with([':', '\u{ff1a}']);
            } else if !before.trim().is_empty() {
                return None;
            }
            let after = at.saturating_add(length);
            written.found.push(call);
            written.blocks.push(rest[at..after].to_owned());
            rest = &rest[after..];
            continue;
        }
        if !written.found.is_empty() && !line.trim().is_empty() {
            return None;
        }
        written.remaining.push_str(line);
        rest = &rest[end..];
    }
    (!written.found.is_empty()).then_some(written)
}

/// The mark that opens or closes a code block on this line, if one does.
fn fence_mark(line: &str) -> Option<&str> {
    let line = line.trim_start_matches([' ', '\t', '>']).trim_end();
    let mark = line
        .chars()
        .next()
        .filter(|mark| matches!(mark, '`' | '~'))?;
    let length = line
        .len()
        .saturating_sub(line.trim_start_matches(mark).len());
    // With another one behind it, it is code within the line.
    (length >= 3 && !line[length..].contains('`')).then(|| &line[..length])
}

/// Whether what stands before a call on its line makes it a quotation: an open
/// code span, the mark of a quoted line, or the indent of a code block.
fn is_shown_after(before: &str) -> bool {
    before.matches('`').count() % 2 == 1
        || before.trim_start().starts_with('>')
        || (before.trim().is_empty() && (before.len() > 3 || before.contains('\t')))
}

/// Parses the call at the start of `block`, returning it and the bytes it spans.
fn call_at(block: &str, offered: &[ToolSpec]) -> Option<(Found, usize)> {
    let inside = block.strip_prefix(OPEN).unwrap_or(block).trim_start();
    if !inside.starts_with(FUNCTION) {
        return tagged_call(block, offered);
    }
    let (call, length) = function_call(inside, offered)?;
    // Some models close the tag without having opened it.
    let after = inside[length..].trim_start();
    let left = after.strip_prefix(CLOSE).unwrap_or(&inside[length..]);
    Some((call, block.len().saturating_sub(left.len())))
}

/// Parses `<tool_call>{...}</tool_call>` at the start of `block`, returning the
/// call and the bytes it spans.
fn tagged_call(block: &str, offered: &[ToolSpec]) -> Option<(Found, usize)> {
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
    const CLOSE: &str = "</function>";
    let name_end = block.find('>')?;
    let name = block.get(FUNCTION.len()..name_end)?.trim();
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
            reasoning_refused: false,
        }
    }

    /// Takes the calls out of a response, returning how many.
    fn recover(outcome: &mut StreamOutcome, offered: &[ToolSpec]) -> usize {
        find(outcome, offered).map_or(0, |written| written.apply(outcome))
    }

    const CALL: &str =
        r#"<tool_call>{"name": "shell", "arguments": {"command": "ls"}}</tool_call>"#;

    #[test]
    fn a_call_that_is_only_shown_stays_text() {
        for text in [
            format!("The file quotes this:\n```\n{CALL}\n```\nIt is only an example."),
            format!("The file quotes this:\n```xml\n{CALL}\n```"),
            format!("~~~\n```\n{CALL}"),
            format!("````\n```\n{CALL}\n```\n````"),
            format!("> ```\n> {CALL}\n> ```"),
            format!("It looks like this:\n\n{CALL}\n\nThe tag is what a parser looks for."),
            format!("{CALL} is how it looks."),
            format!("{CALL}\nThat was one, and this is another:\n{CALL}"),
            format!("Write `{CALL}`"),
            format!("Write `{CALL}` and stop."),
            format!("> {CALL}"),
            format!("Like so:\n\n    {CALL}"),
            format!("\"{CALL}\""),
            "```\n<function=read_file>{\"path\": \"a\"}</function>\n```".to_owned(),
        ] {
            let mut response = outcome(&text);
            assert_eq!(recover(&mut response, &tools()), 0, "{text}");
            assert_eq!(response.text(), text);
            assert_eq!(response.finish, Some(FinishReason::Stop));
        }
    }

    #[test]
    fn a_call_after_an_introduction_is_unclear() {
        for (text, unclear) in [
            (CALL.to_owned(), false),
            (format!("I will look.\n{CALL}\n{CALL}\n"), false),
            (format!("As in\n```\nls\n```\nI will look.\n{CALL}"), false),
            (format!("It looks like this:\n{CALL}"), true),
            (format!("It looks like this:\n\n{CALL}\n"), true),
            (format!("I will look. {CALL}"), true),
        ] {
            let written = find(&outcome(&text), &tools()).expect(&text);
            assert_eq!(written.unclear, unclear, "{text}");
        }
    }

    #[test]
    fn a_call_that_was_read_before_is_known_again() {
        let written = find(&outcome(CALL), &tools()).expect("call");
        assert!(written.repeats(&format!("1  Say this:\n2  {CALL}\n")));
        assert!(!written.repeats("Run ls with the shell tool."));
        let block = "<function=shell>\n<parameter=command>\nls\n</parameter>\n</function>";
        let written = find(&outcome(block), &tools()).expect("call");
        assert!(written.repeats(&format!("  1\t{}", block.replace('\n', "\n  2\t"))));
        assert!(!written.repeats("<b>ls</b>"));
    }

    #[test]
    fn a_function_block_is_read_with_the_tag_around_it() {
        for text in [
            "<tool_call>\n<function=read_file>\n<parameter=path>\na\n</parameter>\n</function>\n</tool_call>",
            // Some models leave the first tag out.
            "<function=read_file>\n<parameter=path>\na\n</parameter>\n</function>\n</tool_call>",
        ] {
            let mut response = outcome(text);
            assert_eq!(recover(&mut response, &tools()), 1, "{text}");
            assert_eq!(response.text(), "");
            assert_eq!(response.tool_calls()[0].2, r#"{"path":"a"}"#);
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

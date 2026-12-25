//! A saved session as one self-contained HTML page.
//!
//! The page loads nothing: the style sheet is inline and there is no script.
//! Every piece of session text passes through the credential redactor and is
//! then escaped, so recorded content can never become markup. The output
//! depends only on the session log, so the same session renders the same
//! bytes.

use std::collections::HashMap;
use std::fmt::Write as _;

use rune_session::event::SessionEvent;
use rune_session::store::SessionState;

/// Most characters of one tool argument list or result shown in full.
pub const SHOWN_CHARS: usize = 16_000;

/// The style sheet, light by default and dark when the reader prefers it.
const STYLE: &str = "\
:root{color-scheme:light dark;--bg:#ffffff;--fg:#1f2328;--muted:#59636e;--line:#d1d9e0;\
--panel:#f6f8fa;--user:#eef4ff;--code:#eff2f5;--add:#1a7f37;--add-bg:#dafbe1;\
--del:#cf222e;--del-bg:#ffebe9;--hunk:#8250df;--err:#cf222e}
@media (prefers-color-scheme: dark){:root{--bg:#0d1117;--fg:#e6edf3;--muted:#9198a1;\
--line:#3d444d;--panel:#151b23;--user:#132339;--code:#1f2630;--add:#3fb950;\
--add-bg:#12261e;--del:#f85149;--del-bg:#2d1214;--hunk:#bc8cff;--err:#f85149}}
*{box-sizing:border-box}
body{margin:0;background:var(--bg);color:var(--fg);\
font:16px/1.5 system-ui,-apple-system,\"Segoe UI\",sans-serif}
main{max-width:56rem;margin:0 auto;padding:2rem 1rem 4rem}
h1{font-size:1.6rem;margin:0 0 1rem;overflow-wrap:anywhere}
h2{font-size:1.1rem;margin:0 0 .75rem}
h3{font-size:.85rem;margin:.75rem 0 .25rem;color:var(--muted);font-weight:600}
dl.meta{display:grid;grid-template-columns:max-content 1fr;gap:.25rem 1rem;margin:0 0 2rem}
dl.meta dt{color:var(--muted)}
dl.meta dd{margin:0;overflow-wrap:anywhere}
section.turn{border-top:1px solid var(--line);padding:1.25rem 0}
.message{border-radius:8px;padding:.75rem 1rem;margin:.5rem 0}
.message.user{background:var(--user)}
.role{font-size:.8rem;font-weight:600;color:var(--muted);margin-bottom:.25rem}
.role time{font-weight:400;margin-left:.5rem}
.message p{margin:.5rem 0;overflow-wrap:anywhere}
code{font:.9em ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;background:var(--code);\
border-radius:4px;padding:.1em .3em}
pre{font:.85rem/1.45 ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;\
background:var(--code);border-radius:6px;padding:.75rem;overflow-x:auto;margin:.5rem 0;\
white-space:pre-wrap;overflow-wrap:anywhere}
pre code{background:none;padding:0;font:inherit}
details.tool,details.compaction{border:1px solid var(--line);border-radius:8px;\
background:var(--panel);margin:.5rem 0;padding:.5rem .75rem}
details summary{cursor:pointer;overflow-wrap:anywhere}
.tool-name{font-weight:600}
.subject{color:var(--muted)}
.status{font-size:.8rem;margin-left:.5rem;color:var(--muted)}
.status.failed{color:var(--err)}
.diff .add{color:var(--add);background:var(--add-bg)}
.diff .del{color:var(--del);background:var(--del-bg)}
.diff .hunk{color:var(--hunk)}
.diff .head{color:var(--muted);font-weight:600}
.diff span{display:block}
p.note{color:var(--muted);font-size:.9rem;margin:.5rem 0}
p.note.failed{color:var(--err)}
footer{border-top:1px solid var(--line);padding-top:1.25rem}
";

/// Renders a stored session as one HTML document.
#[must_use]
pub fn render(state: &SessionState) -> String {
    // A message is what the person typed, not what a command made of it.
    let mut events = state.events.clone();
    rune_session::conversation::as_typed(&mut events);
    let frames: Vec<_> = rune_session::replay::replay_events(&events).collect();
    let mut results: HashMap<&str, (bool, &str)> = HashMap::new();
    let mut repairs: HashMap<&str, String> = HashMap::new();
    let mut model = None;
    let mut tool_calls = 0_usize;
    for frame in &frames {
        match &frame.event {
            SessionEvent::ToolResult {
                call_id,
                ok,
                output,
            } => {
                results.insert(call_id, (*ok, output));
            }
            SessionEvent::ToolCallRepaired {
                call_id,
                from,
                to,
                repairs: changes,
                ..
            } => {
                let mut line = format!("Sent as {from}, ran as {to}");
                if !changes.is_empty() {
                    let _ = write!(line, ": {}", changes.join(", "));
                }
                repairs.insert(call_id, line);
            }
            SessionEvent::ToolCall { .. } => tool_calls = tool_calls.saturating_add(1),
            _ => {}
        }
    }
    for frame in &state.events {
        if let SessionEvent::ModelSet(choice) = &frame.event {
            model = Some(choice.model.as_str());
        }
    }

    let title = state
        .title
        .clone()
        .unwrap_or_else(|| format!("Rune session {}", state.id));
    let mut out = String::new();
    out.push_str("<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n");
    out.push_str("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n");
    out.push_str("<meta name=\"color-scheme\" content=\"light dark\">\n");
    let _ = writeln!(out, "<title>{}</title>", text(&title));
    let _ = writeln!(out, "<style>\n{STYLE}</style>\n</head>\n<body>\n<main>");
    let _ = writeln!(out, "<h1>{}</h1>", text(&title));

    out.push_str("<dl class=\"meta\">\n");
    meta_row(&mut out, "Session", state.id.as_str());
    if let Some(workspace) = &state.workspace {
        meta_row(
            &mut out,
            "Workspace",
            &rune_core::paths::display_path(workspace),
        );
    }
    if let Some(model) = model {
        meta_row(&mut out, "Model", model);
    }
    let started = state.events.first().map(|frame| frame.timestamp_ms);
    let updated = state.events.last().map(|frame| frame.timestamp_ms);
    if let Some(at) = started.and_then(crate::session_log::timestamp) {
        meta_row(&mut out, "Started", &at);
    }
    if let Some(at) = updated.and_then(crate::session_log::timestamp) {
        meta_row(&mut out, "Updated", &at);
    }
    out.push_str("</dl>\n");

    let mut open = false;
    let mut turn = 0_u64;
    for frame in &frames {
        // A note of the loop is Rune's, also where an earlier version kept it
        // among the messages.
        let note = match &frame.event {
            SessionEvent::UserMessage { text } | SessionEvent::HarnessNote { text, .. } => {
                rune_agent::turn::is_harness_note(text)
            }
            _ => false,
        };
        let start_turn = matches!(frame.event, SessionEvent::UserMessage { .. }) && !note;
        let shown = matches!(
            frame.event,
            SessionEvent::UserMessage { .. }
                | SessionEvent::AssistantMessage { .. }
                | SessionEvent::ToolCall { .. }
                | SessionEvent::TurnFailed { .. }
                | SessionEvent::TurnCancelled { .. }
                | SessionEvent::TurnInterrupted { .. }
                | SessionEvent::Compaction { .. }
        );
        if !shown && !note {
            continue;
        }
        if start_turn || !open {
            if open {
                out.push_str("</section>\n");
            }
            turn = turn.saturating_add(1);
            let _ = writeln!(out, "<section class=\"turn\" id=\"turn-{turn}\">");
            open = true;
        }
        match &frame.event {
            SessionEvent::UserMessage { text: message }
            | SessionEvent::HarnessNote { text: message, .. }
                if note =>
            {
                if let Some(shown) = rune_agent::turn::note_shown(message) {
                    let _ = writeln!(out, "<p class=\"note\">{}</p>", text(shown));
                }
            }
            SessionEvent::UserMessage { text: message } => {
                out.push_str("<div class=\"message user\">\n<div class=\"role\">You");
                if let Some(at) = crate::session_log::timestamp(frame.timestamp_ms) {
                    let _ = write!(out, "<time>{}</time>", text(&at));
                }
                out.push_str("</div>\n");
                out.push_str(&prose(message));
                out.push_str("</div>\n");
            }
            SessionEvent::AssistantMessage { text: message, .. } => {
                out.push_str("<div class=\"message assistant\">\n<div class=\"role\">Rune</div>\n");
                out.push_str(&prose(message));
                out.push_str("</div>\n");
            }
            SessionEvent::ToolCall {
                call_id,
                name,
                arguments,
            } => tool_call(
                &mut out,
                name,
                arguments,
                results.get(call_id.as_str()).copied(),
                repairs.get(call_id.as_str()).map(String::as_str),
            ),
            SessionEvent::TurnFailed { code, message, .. } => {
                let _ = writeln!(
                    out,
                    "<p class=\"note failed\">The turn failed ({}): {}</p>",
                    text(&code.to_string()),
                    text(message)
                );
            }
            SessionEvent::TurnCancelled { .. } => {
                out.push_str("<p class=\"note\">The turn was cancelled.</p>\n");
            }
            SessionEvent::TurnInterrupted { .. } => {
                out.push_str("<p class=\"note\">The turn stopped before it finished.</p>\n");
            }
            SessionEvent::Compaction { summary, .. } => {
                out.push_str(
                    "<details class=\"compaction\">\n<summary>Earlier context was compacted</summary>\n",
                );
                out.push_str(&prose(summary));
                out.push_str("</details>\n");
            }
            _ => {}
        }
    }
    if open {
        out.push_str("</section>\n");
    }

    out.push_str("<footer>\n<h2>Usage</h2>\n<dl class=\"meta\">\n");
    meta_row(&mut out, "Turns", &state.turns.to_string());
    meta_row(&mut out, "Tool calls", &tool_calls.to_string());
    meta_row(
        &mut out,
        "Input tokens",
        &state.usage.input_tokens.to_string(),
    );
    meta_row(
        &mut out,
        "Output tokens",
        &state.usage.output_tokens.to_string(),
    );
    meta_row(&mut out, "Total tokens", &state.usage.total().to_string());
    out.push_str("</dl>\n</footer>\n</main>\n</body>\n</html>\n");
    out
}

/// One `<dt>`/`<dd>` pair.
fn meta_row(out: &mut String, label: &str, value: &str) {
    let _ = writeln!(out, "<dt>{label}</dt><dd>{}</dd>", text(value));
}

/// The arguments that a drawn change already tells.
const CHANGE_FIELDS: &[&str] = &["old_string", "new_string", "edits", "content", "input"];

/// One tool call: its name and subject, what it changed or was given besides,
/// and the result.
fn tool_call(
    out: &mut String,
    name: &str,
    arguments: &str,
    result: Option<(bool, &str)>,
    repair: Option<&str>,
) {
    let subject = crate::session::call_subject(arguments);
    let status = match result {
        Some((true, _)) => "<span class=\"status\">ok</span>",
        Some((false, _)) => "<span class=\"status failed\">failed</span>",
        None => "<span class=\"status\">no result</span>",
    };
    let _ = write!(
        out,
        "<details class=\"tool\">\n<summary><span class=\"tool-name\">{}</span>",
        text(name)
    );
    if !subject.is_empty() {
        let _ = write!(out, " <span class=\"subject\">{}</span>", text(&subject));
    }
    let _ = writeln!(out, "{status}</summary>");
    if let Some(repair) = repair {
        let _ = writeln!(out, "<p class=\"note\">{}</p>", text(repair));
    }

    match serde_json::from_str(arguments) {
        Ok(serde_json::Value::Object(fields)) => {
            let worked = result
                .filter(|(ok, _)| *ok)
                .map_or("", |(_, output)| output);
            let change = crate::session::recorded_change(name, arguments, worked);
            if let Some(change) = &change {
                out.push_str("<h3>Change</h3>\n");
                block(out, change, true);
            }
            for (key, value) in &fields {
                let told = change.is_some() && CHANGE_FIELDS.contains(&key.as_str());
                if told || value.as_str() == Some(&subject) {
                    continue;
                }
                let body = value.as_str().map_or_else(
                    || serde_json::to_string_pretty(value).unwrap_or_default(),
                    str::to_owned,
                );
                let _ = writeln!(out, "<h3>{}</h3>", text(&key.replace('_', " ")));
                block(out, &body, looks_like_diff(&body));
            }
        }
        // What a model wrote that is no object at all.
        _ => block(out, arguments, false),
    }
    if let Some((_, output)) = result {
        out.push_str("<h3>Result</h3>\n");
        block(out, output, looks_like_diff(output));
    }
    out.push_str("</details>\n");
}

/// A preformatted block, cut to [`SHOWN_CHARS`] with a note saying so.
fn block(out: &mut String, body: &str, diff: bool) {
    let body = redact(body);
    let body = body.as_str();
    let total = body.chars().count();
    let shown = if total > SHOWN_CHARS {
        let end = body
            .char_indices()
            .nth(SHOWN_CHARS)
            .map_or(body.len(), |(at, _)| at);
        let cut = body.get(..end).unwrap_or(body);
        // A cut at a line end keeps the last shown line whole.
        cut.rfind('\n')
            .map_or(cut, |at| cut.get(..at).unwrap_or(cut))
    } else {
        body
    };
    out.push_str(&preformatted(shown, diff));
    if total > SHOWN_CHARS {
        let _ = writeln!(
            out,
            "<p class=\"note\">Cut to {} of {total} characters.</p>",
            shown.chars().count()
        );
    }
}

/// A `<pre>` block of redacted text, with diff lines marked by their prefix
/// when `diff` is set.
fn preformatted(body: &str, diff: bool) -> String {
    if !diff {
        return format!("<pre><code>{}</code></pre>\n", escape(body));
    }
    let mut out = String::from("<pre class=\"diff\"><code>");
    for line in body.lines() {
        let class = if line.starts_with("+++") || line.starts_with("---") || line.starts_with("***")
        {
            "head"
        } else if line.starts_with("@@") {
            "hunk"
        } else if line.starts_with('+') {
            "add"
        } else if line.starts_with('-') {
            "del"
        } else {
            "context"
        };
        let _ = write!(out, "<span class=\"{class}\">{}</span>", escape(line));
    }
    out.push_str("</code></pre>\n");
    out
}

/// Whether `body` reads as a unified diff or a patch.
fn looks_like_diff(body: &str) -> bool {
    let mut old = false;
    let mut new = false;
    for line in body.lines() {
        if line.starts_with("@@") || line.starts_with("*** Begin Patch") {
            return true;
        }
        old |= line.starts_with("--- ");
        new |= line.starts_with("+++ ");
    }
    old && new
}

/// Message text as paragraphs and code blocks.
///
/// Fenced blocks keep their text exactly; other lines group into paragraphs
/// at blank lines, with backtick spans set as inline code.
fn prose(message: &str) -> String {
    let message = redact(message);
    let mut out = String::new();
    let mut paragraph: Vec<&str> = Vec::new();
    let mut fence: Option<(String, Vec<&str>)> = None;
    for line in message.lines() {
        let marker = line.trim_start().strip_prefix("```");
        if let Some((language, body)) = fence.as_mut() {
            if marker.is_some() {
                let diff = matches!(language.as_str(), "diff" | "patch")
                    || looks_like_diff(&body.join("\n"));
                out.push_str(&preformatted(&body.join("\n"), diff));
                fence = None;
            } else {
                body.push(line);
            }
            continue;
        }
        if let Some(language) = marker {
            flush_paragraph(&mut out, &mut paragraph);
            fence = Some((language.trim().to_ascii_lowercase(), Vec::new()));
        } else if line.trim().is_empty() {
            flush_paragraph(&mut out, &mut paragraph);
        } else {
            paragraph.push(line);
        }
    }
    flush_paragraph(&mut out, &mut paragraph);
    if let Some((language, body)) = fence {
        let diff = matches!(language.as_str(), "diff" | "patch");
        out.push_str(&preformatted(&body.join("\n"), diff));
    }
    out
}

/// Writes the gathered lines as one paragraph and clears them.
fn flush_paragraph(out: &mut String, lines: &mut Vec<&str>) {
    if lines.is_empty() {
        return;
    }
    let rendered: Vec<String> = lines.iter().map(|line| inline(line)).collect();
    let _ = writeln!(out, "<p>{}</p>", rendered.join("<br>\n"));
    lines.clear();
}

/// One line with backtick spans set as inline code. An unmatched backtick
/// stays as text.
fn inline(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(start) = rest.find('`') {
        let after = rest.get(start.saturating_add(1)..).unwrap_or_default();
        let Some(end) = after.find('`') else {
            break;
        };
        out.push_str(&escape(rest.get(..start).unwrap_or_default()));
        let _ = write!(
            out,
            "<code>{}</code>",
            escape(after.get(..end).unwrap_or_default())
        );
        rest = after.get(end.saturating_add(1)..).unwrap_or_default();
    }
    out.push_str(&escape(rest));
    out
}

/// Session text without its secrets, also those a log from before they were
/// masked holds.
fn redact(raw: &str) -> String {
    rune_net::redact::redact(&rune_core::secrets::mask_typed(raw))
}

/// Session text made safe for an element body: redacted, then escaped.
fn text(raw: &str) -> String {
    escape(&redact(raw))
}

/// Escapes the characters that are markup in element bodies and attributes.
fn escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for character in raw.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use rune_core::error::ErrorCode;
    use rune_core::id::EventSeq;
    use rune_session::event::EventFrame;
    use rune_session::store::UsageTotal;

    /// A fake key shaped like a provider key, so the redactor knows it.
    const FAKE_KEY: &str = "sk-fixture0123456789abcdefABCDEF";

    fn state(events: Vec<SessionEvent>) -> SessionState {
        let frames: Vec<EventFrame> = events
            .into_iter()
            .enumerate()
            .map(|(index, event)| {
                let seq = u64::try_from(index).expect("index").saturating_add(1);
                EventFrame::new(
                    EventSeq(seq),
                    1_765_000_000_000_u64.saturating_add(seq.saturating_mul(61_000)),
                    event,
                )
            })
            .collect();
        let mut usage = UsageTotal::default();
        let mut turns = 0_u64;
        let mut title = None;
        let mut workspace = None;
        for frame in &frames {
            match &frame.event {
                SessionEvent::UsageRecorded {
                    input_tokens,
                    output_tokens,
                } => usage.record(*input_tokens, *output_tokens),
                SessionEvent::TurnStarted { .. } => turns = turns.saturating_add(1),
                SessionEvent::TitleSet { title: set } => title = Some(set.clone()),
                SessionEvent::WorkspaceSet { workspace: set } => workspace = Some(set.clone()),
                _ => {}
            }
        }
        SessionState {
            id: "htmlexport01".parse().expect("id"),
            events: frames,
            turns,
            usage,
            title,
            workspace,
            parent: None,
            truncated_at: None,
        }
    }

    fn fixture() -> SessionState {
        state(vec![
            SessionEvent::WorkspaceSet {
                workspace: r"\\?\C:\work\app".into(),
            },
            SessionEvent::TitleSet {
                title: "Fix the <parser> & tests".into(),
            },
            SessionEvent::ModelSet(rune_session::event::Choice {
                model: "model-large".into(),
                effort: rune_core::config::Effort::High,
                provider: None,
                mode: None,
                planning: false,
                spend_limit: None,
            }),
            SessionEvent::TurnStarted { turn: 1 },
            SessionEvent::UserMessage {
                text: "Why does `parse` fail on <script>alert(1)</script>?\nSee https://example.com/issue for the report.".into(),
            },
            SessionEvent::AssistantMessage {
                turn: 1,
                text: "Reading the parser first.".into(),
            },
            SessionEvent::ToolCall {
                call_id: "call_1".into(),
                name: "read_file".into(),
                arguments: r#"{"path":"src/parse.rs"}"#.into(),
            },
            SessionEvent::ToolResult {
                call_id: "call_1".into(),
                ok: true,
                output: "fn parse(input: &str) -> Vec<Token> {\n    todo!()\n}".into(),
            },
            SessionEvent::ToolCall {
                call_id: "call_2".into(),
                name: "apply_patch".into(),
                arguments: serde_json::json!({
                    "patch": "*** Begin Patch\n*** Update File: src/parse.rs\n@@ fn parse\n-    todo!()\n+    lex(input)\n*** End Patch"
                })
                .to_string(),
            },
            SessionEvent::ToolCallRepaired {
                call_id: "call_2".into(),
                from: "patch".into(),
                to: "apply_patch".into(),
                repairs: vec!["renamed the tool".into()],
                arguments: None,
            },
            SessionEvent::ToolResult {
                call_id: "call_2".into(),
                ok: true,
                output: "--- a/src/parse.rs\n+++ b/src/parse.rs\n@@ -1,3 +1,3 @@\n fn parse(input: &str) -> Vec<Token> {\n-    todo!()\n+    lex(input)\n }".into(),
            },
            SessionEvent::ToolCall {
                call_id: "call_3".into(),
                name: "run_command".into(),
                arguments: r#"{"command":"printenv"}"#.into(),
            },
            SessionEvent::ToolResult {
                call_id: "call_3".into(),
                ok: false,
                output: format!("HOME=/home/dev\nprovider key {FAKE_KEY} loaded\nexit status 1"),
            },
            SessionEvent::AssistantMessage {
                turn: 1,
                text: "The parser now calls `lex`:\n\n```rust\nfn parse(input: &str) -> Vec<Token> {\n    lex(input)\n}\n```\n\nRun the tests next.\nThey should pass.".into(),
            },
            SessionEvent::UsageRecorded {
                input_tokens: 1200,
                output_tokens: 340,
            },
            SessionEvent::TurnFinished { turn: 1 },
            SessionEvent::Compaction {
                through: 16,
                summary: "The parser was fixed to call `lex`.".into(),
            },
            SessionEvent::TurnStarted { turn: 2 },
            SessionEvent::UserMessage {
                text: "Now run the tests.".into(),
            },
            SessionEvent::TurnFailed {
                turn: 2,
                code: ErrorCode::Internal,
                message: "provider closed the stream".into(),
            },
            SessionEvent::TurnStarted { turn: 3 },
            SessionEvent::UserMessage {
                text: "Try again.".into(),
            },
            SessionEvent::TurnCancelled { turn: 3 },
        ])
    }

    fn golden_path() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/session_export.html")
    }

    /// Set `RUNE_BLESS_HTML=1` to rewrite the expected page, then review its diff.
    #[test]
    fn fixture_session_matches_the_expected_page() {
        let actual = render(&fixture());
        let path = golden_path();
        if std::env::var_os("RUNE_BLESS_HTML").is_some_and(|value| value == "1") {
            std::fs::write(&path, &actual).expect("write expected page");
        }
        let expected = std::fs::read_to_string(&path).expect("expected page");
        assert_eq!(
            actual, expected,
            "run with RUNE_BLESS_HTML=1 to accept the new page, then review the fixture diff"
        );
        assert_eq!(render(&fixture()), actual, "rendering is deterministic");
    }

    #[test]
    fn session_text_is_escaped() {
        let page = render(&fixture());
        assert!(!page.contains("<script>"), "{page}");
        assert!(page.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(page.contains("<title>Fix the &lt;parser&gt; &amp; tests</title>"));
        assert!(page.contains("Vec&lt;Token&gt;"));
    }

    #[test]
    fn page_loads_nothing_from_the_network() {
        let page = render(&fixture());
        assert!(
            page.contains("https://example.com/issue"),
            "link kept as text"
        );
        let lower = page.to_ascii_lowercase();
        for attribute in ["src=", "href=", "url(", "@import", "<script", "<link"] {
            assert!(!lower.contains(attribute), "{attribute} in {page}");
        }
    }

    #[test]
    fn secrets_in_tool_results_are_redacted() {
        let page = render(&fixture());
        assert!(!page.contains(FAKE_KEY), "{page}");
        assert!(!page.contains("sk-fixture"), "{page}");
        assert!(page.contains("provider key [redacted] loaded"), "{page}");
    }

    #[test]
    fn header_uses_the_display_form_of_the_workspace() {
        let page = render(&fixture());
        assert!(page.contains(r"<dd>C:\work\app</dd>"), "{page}");
        assert!(!page.contains(r"\\?\"), "{page}");
        assert!(page.contains("<dd>model-large</dd>"));
    }

    #[test]
    fn a_change_is_drawn_and_a_note_of_the_loop_is_not_the_users() {
        let note = |text: &str| SessionEvent::HarnessNote {
            at: 1,
            placement: rune_session::event::NotePlacement::UserTurn,
            text: text.into(),
        };
        let page = render(&state(vec![
            SessionEvent::UserMessage {
                text: "Write an AGENTS.md file at the root".into(),
            },
            SessionEvent::Typed {
                text: "/init".into(),
            },
            SessionEvent::ToolCall {
                call_id: "c".into(),
                name: "edit_file".into(),
                arguments: r#"{"path":"a.py","old_string":"x = 1\ny","new_string":"x = 2\ny"}"#
                    .into(),
            },
            SessionEvent::ToolResult {
                call_id: "c".into(),
                ok: true,
                output: "Edited".into(),
            },
            note("<harness_check>The run stopped somewhere.</harness_check>"),
        ]));
        assert!(page.contains("<p>/init</p>"), "{page}");
        assert!(!page.contains("AGENTS.md"), "{page}");
        assert!(
            page.contains("<span class=\"del\">- x = 1</span><span class=\"add\">+ x = 2</span>"),
            "{page}"
        );
        for never in ["old_string", "old string", "{&quot;", "harness_check"] {
            assert!(!page.contains(never), "{never} in {page}");
        }
        assert_eq!(page.matches("class=\"message user\"").count(), 1);
    }

    #[test]
    fn long_results_are_cut_with_a_note() {
        let long = (0..4_000).fold(String::new(), |mut text, line| {
            let _ = writeln!(text, "line {line}");
            text
        });
        let page = render(&state(vec![
            SessionEvent::UserMessage { text: "go".into() },
            SessionEvent::ToolCall {
                call_id: "c".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            },
            SessionEvent::ToolResult {
                call_id: "c".into(),
                ok: true,
                output: long.clone(),
            },
        ]));
        assert!(page.contains("line 100\n"));
        assert!(!page.contains("line 3999"));
        assert!(page.contains(&format!("of {} characters.", long.chars().count())));
    }

    #[test]
    fn inline_code_and_unmatched_backticks() {
        assert_eq!(inline("a `b<c>` d"), "a <code>b&lt;c&gt;</code> d");
        assert_eq!(inline("a ` b"), "a ` b");
    }
}

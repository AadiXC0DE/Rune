//! `rune acp` as the applications that drive coding agents use it.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

#[path = "support/editor.rs"]
mod editor;
mod support;
use editor::{Editor, rune};

use std::path::Path;

use rune_testkit::routes::{Reply, RouteServer};
use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::{Value, json};

/// What `rune usage --json` counts under this profile.
fn counted(root: &Path) -> Value {
    let output = rune(root, "http://127.0.0.1:9")
        .args(["usage", "--json"])
        .output()
        .expect("usage");
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).expect("json")
}

/// The last update of this kind.
fn last<'a>(editor: &'a Editor, kind: &str) -> &'a Value {
    editor
        .updates
        .iter()
        .rfind(|update| update["sessionUpdate"] == kind)
        .unwrap_or_else(|| panic!("no {kind}: {:?}", editor.updates))
}

const PRICED: &str = "[models.chat_completions]\nid = 'fixture-model'\n\
                      prices = { input = 1000000, output = 1000000 }\n";

#[test]
fn a_turn_says_what_it_used_with_its_children_and_the_session_what_it_cost() {
    let root = tempfile::tempdir().expect("temporary directory");
    std::fs::write(root.path().join("a.txt"), "text\n").expect("file");
    let provider = ScriptedProvider::start(vec![
        Turn::call(
            "delegate",
            "subagent",
            r#"{"action":"run","task":"Read a.txt."}"#,
        ),
        // The child's two requests.
        Turn::call("read", "read_file", r#"{"path":"a.txt"}"#),
        Turn::text("it says text"),
        Turn::text("done"),
        Turn::text("again"),
    ]);
    let mut editor = Editor::start(root.path(), &provider, PRICED);
    let session = editor.open(root.path());
    let first = editor.say(3, &session, "go")["usage"].clone();
    let total = counted(root.path());
    assert_eq!(total["requests"], 4, "{total}");
    let tokens = |name: &str| total["tokens"][name].as_u64().expect("a count");
    assert_eq!(first["inputTokens"], tokens("input_tokens"), "{total}");
    assert_eq!(first["outputTokens"], tokens("output_tokens"), "{total}");
    assert_eq!(
        first["totalTokens"].as_u64(),
        Some(tokens("input_tokens") + tokens("output_tokens"))
    );
    assert_eq!(first["cachedReadTokens"], tokens("cache_read_tokens"));

    // The next turn is counted by itself, the cost for the session.
    let second = editor.say(4, &session, "and again")["usage"].clone();
    let sent = provider.requests();
    let newest = sent.last().expect("a request");
    assert_eq!(second["inputTokens"], newest.prompt_tokens);
    assert_eq!(second["outputTokens"], newest.completion_tokens);
    let cost = &last(&editor, "usage_update")["cost"];
    let total = counted(root.path());
    let dollars: f64 = total["total_cost"]
        .as_str()
        .and_then(|cost| cost.trim_start_matches('$').parse().ok())
        .unwrap_or_else(|| panic!("{total}"));
    let said = cost["amount"].as_f64().expect("a cost");
    assert!((said - dollars).abs() < 1e-6, "{cost} against {total}");
}

#[test]
fn a_turn_that_is_stopped_says_what_it_used_until_then() {
    let root = tempfile::tempdir().expect("temporary directory");
    let provider = ScriptedProvider::start(vec![
        Turn::call(
            "c1",
            "shell",
            r#"{"action":"run","command":"echo not yet"}"#,
        ),
        Turn::text("must not be asked for"),
    ]);
    let config = format!("permission_mode = 'ask'\n{PRICED}");
    let mut editor = Editor::start(root.path(), &provider, &config);
    editor.holds = true;
    let session = editor.open(root.path());
    editor.send(
        &json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt",
        "params": {"sessionId": session, "prompt": [{"type": "text", "text": "go"}]}}),
    );
    editor.wait_until_asked();
    editor.notify("session/cancel", &json!({"sessionId": session}));
    let ended = editor.answer_of(3);
    assert_eq!(ended["result"]["stopReason"], "cancelled", "{ended}");
    let asked = &provider.requests()[0];
    let usage = &ended["result"]["usage"];
    assert_eq!(usage["inputTokens"], asked.prompt_tokens, "{ended}");
    assert_eq!(usage["outputTokens"], asked.completion_tokens, "{ended}");
    assert!(last(&editor, "usage_update")["cost"]["amount"].as_f64() > Some(0.0));
}

#[test]
fn what_a_provider_does_not_count_is_not_made_up() {
    let server = RouteServer::start(|_| {
        Reply::events(&[
            json!({"choices": [{"index": 0, "delta": {"content": "hello"}}]}),
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
        ])
    });
    let root = tempfile::tempdir().expect("temporary directory");
    let unused = ScriptedProvider::start(Vec::new());
    let address = format!("{}/v1", server.address());
    let mut editor = Editor::start_with(root.path(), &unused, "", &[("RUNE_BASE_URL", &address)]);
    let session = editor.open(root.path());
    let ended = editor.say(3, &session, "hi");
    assert_eq!(ended["stopReason"], "end_turn");
    assert_eq!(ended.get("usage"), None, "{ended}");
}

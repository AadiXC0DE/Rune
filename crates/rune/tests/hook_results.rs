//! What a `pre_tool` hook's exit status and output mean for a call.

#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::process::Command;

use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::{Value, json};

/// Runs one tool call under a hook with this Python body and returns the
/// result the model was given.
fn result_under(body: &str) -> String {
    let root = tempfile::tempdir().expect("temporary directory");
    let script = root.path().join("hook.py");
    std::fs::write(&script, format!("import sys\n{body}\n")).expect("hook script");
    std::fs::write(root.path().join("notes.txt"), "note text\n").expect("notes");
    // JSON strings are TOML strings too, whatever separators the paths have.
    let argv = json!([support::python(), script]);
    let config = root.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[[hooks]]\nevent = \"pre_tool\"\nname = \"check\"\nargv = {argv}\ntimeout_ms = 30000\n"
        ),
    )
    .expect("configuration");
    let provider = ScriptedProvider::start(vec![
        Turn::call("read", "read_file", r#"{"path":"notes.txt"}"#),
        Turn::text("done"),
    ]);
    let output = Command::new(env!("CARGO_BIN_EXE_rune"))
        .isolated_env()
        .with_external_programs()
        .env("HOME", root.path())
        .env("RUNE_HOME", root.path().join("state"))
        .env("RUNE_CONFIG", &config)
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("RUNE_PROVIDER", "chat_completions")
        .env("RUNE_BASE_URL", provider.base_url())
        .env("RUNE_MODEL", "fixture-model")
        .env("RUNE_API_KEY_ENV", "RUNE_HOOK_TEST_KEY")
        .env("RUNE_HOOK_TEST_KEY", "fixture-key")
        .current_dir(root.path())
        .args(["ask", "read the notes"])
        .output()
        .expect("run rune");
    let requests = provider.requests();
    let body: Value = serde_json::from_str(
        &requests
            .get(1)
            .unwrap_or_else(|| panic!("no second request: {output:?}"))
            .body,
    )
    .expect("request body");
    body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("a result")["content"]
        .to_string()
}

#[test]
fn a_hook_with_nothing_to_say_lets_the_call_run() {
    for body in ["pass", "print('{}')"] {
        let result = result_under(body);
        assert!(result.contains("note text"), "{body}: {result}");
    }
}

#[test]
fn exit_status_two_refuses_the_call_with_the_reason_the_hook_gave() {
    for body in [
        "print('house rule', file=sys.stderr); sys.exit(2)",
        "print('house rule'); sys.exit(2)",
        "print('{\"decision\": \"deny\", \"reason\": \"house rule\"}'); sys.exit(2)",
    ] {
        let result = result_under(body);
        assert!(!result.contains("note text"), "{body}: {result}");
        assert!(result.contains("house rule"), "{body}: {result}");
    }
}

#[test]
fn a_hook_that_breaks_refuses_the_call_and_says_what_broke() {
    let result = result_under("raise KeyError('missing setting')");
    assert!(!result.contains("note text"), "{result}");
    assert!(result.contains("missing setting"), "{result}");
}

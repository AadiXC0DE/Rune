//! What is piped into `rune ask` beside a prompt reaches the model with it.

#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::io::Write as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};

use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::Value;

fn ask(root: &Path, provider: &ScriptedProvider, arguments: &[&str]) -> Child {
    Command::new(env!("CARGO_BIN_EXE_rune"))
        .isolated_env()
        .env("HOME", root)
        .env("RUNE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("RUNE_PROVIDER", "chat_completions")
        .env("RUNE_BASE_URL", provider.base_url())
        .env("RUNE_MODEL", "fixture-model")
        .env("RUNE_API_KEY_ENV", "RUNE_PIPE_TEST_KEY")
        .env("RUNE_PIPE_TEST_KEY", "fixture-key")
        .current_dir(root)
        .arg("ask")
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run rune")
}

/// The user's message of the only request.
fn sent(provider: &ScriptedProvider) -> String {
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let body: Value = serde_json::from_str(&requests[0].body).expect("request body");
    body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .find(|message| message["role"] == "user")
        .expect("a user message")["content"]
        .to_string()
}

#[test]
fn a_prompt_and_what_is_piped_in_are_both_sent() {
    let root = tempfile::tempdir().expect("temporary directory");
    let provider = ScriptedProvider::start(vec![Turn::text("done")]);
    let mut child = ask(root.path(), &provider, &["explain", "this log"]);
    let mut input = child.stdin.take().expect("stdin");
    input.write_all(b"first line\nlast line\n").expect("write");
    drop(input);
    let output = child.wait_with_output().expect("output");
    assert!(output.status.success(), "{output:?}");
    let sent = sent(&provider);
    let prompt = sent.find("explain this log").expect("the prompt");
    let piped = sent.find("first line").expect("the piped text");
    assert!(prompt < piped && sent.contains("last line"), "{sent}");
}

#[test]
fn input_alone_is_still_the_prompt() {
    let root = tempfile::tempdir().expect("temporary directory");
    let provider = ScriptedProvider::start(vec![Turn::text("done")]);
    let mut child = ask(root.path(), &provider, &[]);
    let mut input = child.stdin.take().expect("stdin");
    input.write_all(b"only this\n").expect("write");
    drop(input);
    let output = child.wait_with_output().expect("output");
    assert!(output.status.success(), "{output:?}");
    let sent = sent(&provider);
    assert!(
        sent.contains("only this") && !sent.contains("standard-input"),
        "{sent}"
    );
}

#[test]
fn a_pipe_nothing_is_written_to_does_not_hold_the_prompt() {
    let root = tempfile::tempdir().expect("temporary directory");
    let provider = ScriptedProvider::start(vec![Turn::text("done")]);
    let mut child = ask(root.path(), &provider, &["just this"]);
    // Kept open until the run is over, as a careless caller does.
    let input = child.stdin.take().expect("stdin");
    let output = child.wait_with_output().expect("output");
    drop(input);
    assert!(output.status.success(), "{output:?}");
    assert!(sent(&provider).contains("just this"));
    // Most programs that run another one leave it open, so it is no news.
    assert!(output.stderr.is_empty(), "{output:?}");
}

#[test]
fn input_that_comes_after_the_prompt_had_gone_is_named() {
    let root = tempfile::tempdir().expect("temporary directory");
    let mut slow = Turn::text("done");
    slow.delay_ms = 3_000;
    let provider = ScriptedProvider::start(vec![slow]);
    let mut child = ask(root.path(), &provider, &["just this"]);
    let mut input = child.stdin.take().expect("stdin");
    let begun = std::time::Instant::now();
    while provider.request_count() == 0 {
        assert!(begun.elapsed().as_secs() < 60, "no request");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    input
        .write_all(
            b"too late
",
        )
        .expect("write");
    drop(input);
    let output = child.wait_with_output().expect("output");
    assert!(output.status.success(), "{output:?}");
    assert!(!sent(&provider).contains("too late"));
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(
        errors.contains("came after the prompt had gone"),
        "{errors}"
    );
}

#[test]
fn an_empty_pipe_adds_nothing() {
    let root = tempfile::tempdir().expect("temporary directory");
    let provider = ScriptedProvider::start(vec![Turn::text("done")]);
    let mut child = ask(root.path(), &provider, &["just this"]);
    drop(child.stdin.take());
    let output = child.wait_with_output().expect("output");
    assert!(output.status.success(), "{output:?}");
    assert!(!sent(&provider).contains("standard-input"));
    assert!(output.stderr.is_empty(), "{output:?}");
}

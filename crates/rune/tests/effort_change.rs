//! Another reasoning effort inside a conversation with a Claude model leaves
//! everything sent before as it was, so the provider goes on from its cache and
//! takes back the reasoning it wrote.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod support;
use support::CommandExt as _;

use std::fmt::Write as _;
use std::hash::{Hash as _, Hasher as _};
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use rune_testkit::routes::{Asked, Reply, RouteServer};
use serde_json::{Value, json};

const BETA: &str = "mid-conversation-output-config-2026-07-01";
const SONNET_5: &str = "claude-sonnet-5";
const SUMMARY: &str = "## Goal\n- answer\n## Constraints\n- none\n## Decisions\n- none\n## State\n### Done\n- two answers\n### In progress\n- none\n### Blocked\n- none\n## Next steps\n- answer\n## Files that matter\n- none\n## Facts to keep\n- none";

/// `value` without its cache markers, which are no part of what a model reads.
fn unmarked(value: &Value) -> Value {
    match value {
        Value::Object(fields) => fields
            .iter()
            .filter(|(name, _)| *name != "cache_control")
            .map(|(name, value)| (name.clone(), unmarked(value)))
            .collect(),
        Value::Array(items) => items.iter().map(unmarked).collect(),
        other => other.clone(),
    }
}

fn messages(body: &Value) -> Vec<Value> {
    let messages = unmarked(&body["messages"]);
    messages.as_array().cloned().unwrap_or_default()
}

/// The signature of reasoning written after `before`.
fn signature(body: &Value, before: &[Value]) -> String {
    let mut hasher = std::hash::DefaultHasher::new();
    let read = json!([unmarked(&body["system"]), unmarked(&body["tools"]), before]);
    read.to_string().hash(&mut hasher);
    format!("sig-{:x}", hasher.finish())
}

/// What the endpoint refuses, as its documentation has it.
fn refusal(asked: &Asked, body: &Value) -> Option<String> {
    let messages = messages(body);
    for (index, message) in messages.iter().enumerate() {
        if message["role"] == "system" {
            if asked.header("anthropic-beta") != Some(BETA) {
                return Some(format!(
                    "messages.{index}.output_config: Extra inputs are not permitted"
                ));
            }
            if body["model"] == SONNET_5 {
                return Some("this model does not support per-turn effort".to_owned());
            }
        }
        for block in message["content"].as_array().into_iter().flatten() {
            if block["type"] == "thinking"
                && block["signature"] != signature(body, &messages[..index])
            {
                return Some(format!(
                    "messages.{index}.content.0: Invalid `signature` in `thinking` block. The \
                     block is bound to a different conversation."
                ));
            }
        }
    }
    None
}

/// Thinks before every answer, and reads a file when a message says `look`.
fn server() -> RouteServer {
    RouteServer::start(|asked| {
        if !asked.path.ends_with("/messages") {
            return Reply::missing();
        }
        let body = asked.json();
        if let Some(message) = refusal(asked, &body) {
            return Reply::error(
                400,
                &json!({"type": "error", "error": {
                    "type": "invalid_request_error", "message": message,
                }}),
            );
        }
        let messages = messages(&body);
        let last = messages.last().map(Value::to_string).unwrap_or_default();
        let (answer, delta, stop) = if last.contains("two look") {
            (
                json!({"type": "tool_use", "id": format!("c{}", messages.len()), "name": "read_file", "input": {}}),
                json!({"type": "input_json_delta", "partial_json": "{\"path\":\"notes.txt\"}"}),
                "tool_use",
            )
        } else {
            let text = if last.contains("Reply with text only and call no tools") {
                SUMMARY
            } else {
                "Answered."
            };
            (
                json!({"type": "text", "text": ""}),
                json!({"type": "text_delta", "text": text}),
                "end_turn",
            )
        };
        Reply::events(&[
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 1000, "output_tokens": 1}}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "Hm."}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": signature(&body, &messages)}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1, "content_block": answer}),
            json!({"type": "content_block_delta", "index": 1, "delta": delta}),
            json!({"type": "content_block_stop", "index": 1}),
            json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 5}}),
            json!({"type": "message_stop"}),
        ])
    })
}

/// Runs a session of `rune` in `root`, typing `input`, and returns what it showed.
fn session(server: &RouteServer, root: &Path, model: &str, args: &[&str], input: &str) -> String {
    let project = root.join("project");
    std::fs::create_dir_all(&project).expect("project");
    std::fs::write(project.join("notes.txt"), "a note\n").expect("notes");
    let mut child = Command::new(env!("CARGO_BIN_EXE_rune"))
        .isolated_env()
        .env("HOME", root)
        .env("RUNE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("RUNE_CONFIG", root.join("fixture.toml"))
        .env("RUNE_BASE_URL", server.address())
        .env("RUNE_API_KEY_ENV", "FIXTURE_KEY")
        .env("FIXTURE_KEY", "fixture-key-0123456789")
        .env("RUNE_MODEL", model)
        .env("RUNE_CONTEXT_WINDOW", "200000")
        .env("RUNE_ALLOW_UNSANDBOXED", "1")
        .current_dir(&project)
        .arg("--accessible")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("rune");
    let mut typed = child.stdin.take().expect("input");
    write!(typed, "{input}\n/quit\n").expect("typed");
    drop(typed);
    let output = child.wait_with_output().expect("output");
    let shown = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(output.status.success(), "{shown}");
    assert!(!shown.contains("HTTP 400"), "{shown}");
    shown
}

/// A folder whose settings say what this server is known to take.
fn home(in_messages: bool) -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("folder");
    std::fs::write(
        root.path().join("fixture.toml"),
        format!(
            "provider = \"anthropic\"\neffort = \"high\"\nsession_titles = false\n\
             [limits]\ncompaction_keep_tokens = 0\n\
             [providers.anthropic.compat]\neffort_in_messages = {in_messages}\n"
        ),
    )
    .expect("settings");
    root
}

fn sent(server: &RouteServer) -> Vec<Asked> {
    let mut asked = server.asked();
    asked.retain(|asked| asked.path.ends_with("/messages"));
    asked
}

/// The level at the top of a request, then each one inside it with the start of
/// the message it stands before.
fn levels(asked: &Asked) -> String {
    let body = asked.json();
    let messages = messages(&body);
    let mut told = body["output_config"]["effort"].to_string();
    for pair in messages.windows(2) {
        if pair[0]["role"] == "system" {
            assert_eq!(pair[0]["content"], json!([]));
            let text = pair[1]["content"][0]["text"].as_str().expect("a message");
            write!(
                told,
                " {}@{}",
                pair[0]["output_config"]["effort"],
                text.split_whitespace().next().unwrap_or_default()
            )
            .expect("text");
        }
    }
    told.replace('"', "")
}

/// Asserts that `next` repeats all of `before`, and may keep it in the cache.
fn extends(before: &Asked, next: &Asked) {
    let (before, next) = (before.json(), next.json());
    for part in ["system", "tools", "output_config"] {
        assert_eq!(before[part], next[part], "{part}");
    }
    let (old, new) = (messages(&before), messages(&next));
    assert_eq!(old[..], new[..old.len()]);
    assert!(next.to_string().matches("cache_control").count() <= 4);
    let marked = next["messages"].as_array().expect("messages").last();
    let blocks = marked.expect("a message")["content"].as_array();
    let last = blocks.and_then(|blocks| blocks.last()).expect("a block");
    assert!(last.get("cache_control").is_some(), "{last}");
}

#[test]
fn a_new_effort_keeps_what_was_sent_through_a_resume_too() {
    let (server, home) = (server(), home(true));
    let model = "claude-opus-5-6";
    let shown = session(
        &server,
        home.path(),
        model,
        &[],
        "one\n/effort low\ntwo look\n/effort high\n/effort low\nthree",
    );
    assert!(!shown.contains("pays for"), "{shown}");
    let shown = session(
        &server,
        home.path(),
        model,
        &["resume", "last"],
        "/effort low\nfour\n/effort max\nfive",
    );
    // Three of them are what the resume shows of the session.
    assert_eq!(shown.matches("Answered.").count(), 5, "{shown}");
    let sent = sent(&server);
    let told: Vec<String> = sent.iter().map(levels).collect();
    assert_eq!(
        told,
        [
            "high",
            "high low@two",
            // With the result of the call.
            "high low@two",
            "high low@two",
            "high low@two",
            "high low@two max@five",
        ]
    );
    for pair in sent.windows(2) {
        extends(&pair[0], &pair[1]);
    }
    let betas: Vec<_> = sent
        .iter()
        .map(|asked| asked.header("anthropic-beta"))
        .collect();
    assert_eq!(betas[0], None);
    assert!(betas[1..].iter().all(|beta| *beta == Some(BETA)));
}

#[test]
fn an_endpoint_or_a_model_that_cannot_take_it_is_asked_the_old_way() {
    for (model, in_messages) in [("claude-opus-5-6", false), (SONNET_5, true)] {
        let (server, home) = (server(), home(in_messages));
        let shown = session(&server, home.path(), model, &[], "one\n/effort low\ntwo");
        assert!(
            shown.contains("the next one pays for the whole conversation again"),
            "{shown}"
        );
        let sent = sent(&server);
        let told: Vec<String> = sent.iter().map(levels).collect();
        assert_eq!(told, ["high", "low"], "{model}");
        assert!(
            sent.iter()
                .all(|asked| asked.header("anthropic-beta").is_none())
        );
    }
}

#[test]
fn going_back_to_before_the_change_takes_it_back() {
    let (server, home) = (server(), home(true));
    let shown = session(
        &server,
        home.path(),
        "claude-opus-5-6",
        &[],
        "one\n/effort low\ntwo\n/rewind 1\nagain\n/rewind 1\n/effort high\nmore",
    );
    let sent = sent(&server);
    let told: Vec<String> = sent.iter().map(levels).collect();
    assert_eq!(
        told,
        ["high", "high low@two", "high low@again", "high"],
        "{shown}"
    );
    for later in &sent[1..] {
        extends(&sent[0], later);
    }
}

#[test]
fn a_summary_reads_the_cache_and_starts_afresh() {
    let (server, home) = (server(), home(true));
    let shown = session(
        &server,
        home.path(),
        "claude-opus-5-6",
        &[],
        "one\n/effort low\ntwo\n/compact\nthree\n/effort max\nfour",
    );
    let sent = sent(&server);
    let told: Vec<String> = sent.iter().map(levels).collect();
    assert_eq!(
        told,
        [
            "high",
            "high low@two",
            "high low@two",
            "low",
            "low max@four"
        ],
        "{shown}"
    );
    let (two, summary) = (sent[1].json(), sent[2].json());
    let (old, new) = (messages(&two), messages(&summary));
    assert_eq!(old[..], new[..old.len()]);
    assert_eq!(two["output_config"], summary["output_config"]);
    extends(&sent[3], &sent[4]);
}

#[test]
fn each_model_reads_the_conversation_as_it_was_sent() {
    let (server, home) = (server(), home(true));
    let shown = session(
        &server,
        home.path(),
        "claude-opus-5-6",
        &[],
        "one\n/effort low\ntwo\n/model claude-fable-5-2\nthree\n/model claude-sonnet-5\nfour\n\
         /model claude-opus-5-6\nfive",
    );
    let sent = sent(&server);
    let models: Vec<Value> = sent
        .iter()
        .map(|asked| asked.json()["model"].clone())
        .collect();
    let told: Vec<String> = sent.iter().map(levels).collect();
    // The older model refuses the reasoning written behind the change, and is asked
    // again without it.
    assert_eq!(
        told[..3],
        ["high", "high low@two", "high low@two"],
        "{shown}"
    );
    assert_eq!(models[2], "claude-fable-5-2");
    extends(&sent[1], &sent[2]);
    assert!(models[3..].contains(&json!(SONNET_5)));
    for (model, told) in models.iter().zip(&told).skip(3) {
        let expected = if model == SONNET_5 {
            "low"
        } else {
            "high low@two"
        };
        assert_eq!(told, expected, "{shown}");
    }
    assert_eq!(models.last(), Some(&json!("claude-opus-5-6")));
}

//! Some models take back the reasoning they wrote only behind the very text they
//! wrote it for. A session whose instructions change goes on all the same.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod support;
use support::CommandExt as _;

use std::io::Write as _;
use std::process::{Command, Stdio};

use rune_testkit::routes::{Asked, Reply, RouteServer};
use serde_json::{Value, json};

/// The refusal, as the endpoint words it.
const REFUSAL: &str = "messages.1.content.0: Invalid `signature` in `thinking` block. The block is \
                       bound to a different conversation. Remove the block, or set another option.";

/// What the signatures of a request were made for: here the instructions alone.
fn bound_to(body: &Value) -> String {
    format!("sig-{}", body["system"].to_string().len())
}

fn signatures(body: &Value) -> Vec<String> {
    body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter_map(|block| block["signature"].as_str())
        .map(str::to_owned)
        .collect()
}

fn server() -> RouteServer {
    RouteServer::start(|asked| {
        if !asked.path.ends_with("/messages") {
            return Reply::missing();
        }
        let body = asked.json();
        let signature = bound_to(&body);
        if signatures(&body).iter().any(|held| *held != signature) {
            return Reply::error(
                400,
                &json!({"type": "error", "error": {
                    "type": "invalid_request_error", "message": REFUSAL,
                }}),
            );
        }
        Reply::events(&[
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 10, "output_tokens": 1}}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "Hm."}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": signature}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "Answered."}}),
            json!({"type": "content_block_stop", "index": 1}),
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
            json!({"type": "message_stop"}),
        ])
    })
}

#[test]
fn a_session_goes_on_after_its_instructions_changed() {
    let server = server();
    let root = tempfile::tempdir().expect("folder");
    let project = root.path().join("project");
    std::fs::create_dir(&project).expect("project");
    std::fs::write(project.join("AGENTS.md"), "Be brief.\n").expect("instructions");
    let mut child = Command::new(env!("CARGO_BIN_EXE_rune"))
        .isolated_env()
        .env("HOME", root.path())
        .env("RUNE_HOME", root.path().join("state"))
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("RUNE_PROVIDER", "anthropic")
        .env("RUNE_BASE_URL", server.address())
        .env("RUNE_MODEL", "claude-sonnet-5-6")
        .env("RUNE_API_KEY_ENV", "FIXTURE_KEY")
        .env("FIXTURE_KEY", "fixture-key-0123456789")
        .env("RUNE_ALLOW_UNSANDBOXED", "1")
        .current_dir(&project)
        .arg("--accessible")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("rune");
    let asked = || -> Vec<Asked> {
        server
            .asked()
            .into_iter()
            .filter(|asked| asked.path.ends_with("/messages"))
            .collect()
    };
    let wait_for = |requests: usize| {
        for _ in 0..600 {
            if asked().len() >= requests {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("only {} requests", asked().len());
    };
    let mut input = child.stdin.take().expect("input");
    writeln!(input, "one").expect("typed");
    wait_for(1);
    std::fs::write(project.join("AGENTS.md"), "Be brief, and polite to all.\n").expect("change");
    writeln!(input, "/reload\ntwo\nthree\n/quit").expect("typed");
    drop(input);
    let output = child.wait_with_output().expect("output");
    let shown = String::from_utf8_lossy(&output.stdout);
    let sent: Vec<Value> = asked().iter().map(Asked::json).collect();
    // One, the refused two, two again, three.
    assert_eq!(sent.len(), 4, "{shown}");
    assert_eq!(shown.matches("Answered.").count(), 3, "{shown}");
    assert!(!shown.contains("HTTP 400"), "{shown}");
    assert_eq!(signatures(&sent[1]).len(), 1);
    assert_eq!(signatures(&sent[2]), Vec::<String>::new());
    // What was said since is kept, and what was refused is not tried again.
    assert_eq!(signatures(&sent[3]), [bound_to(&sent[3])]);
    let said = sent[3]["messages"].to_string();
    for text in ["one", "two", "three"] {
        assert!(said.contains(text), "{said}");
    }
}

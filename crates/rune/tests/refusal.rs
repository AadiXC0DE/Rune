//! A provider that declines a request on policy grounds is said to have done
//! so, and the same request can go to another model unchanged.

#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;
#[path = "support/editor.rs"]
mod editor;
use editor::Editor;
#[cfg(windows)]
#[path = "support/two_providers.rs"]
mod two_providers;

use std::io::Write as _;
use std::process::{Command, Stdio};

use rune_testkit::routes::{Asked, Reply, RouteServer};
use serde_json::{Value, json};

/// Runs `lines` in a session of `provider` and returns what it printed with
/// the bodies of the requests for an answer.
fn session(provider: &str, server: &RouteServer, lines: &str) -> (String, Vec<Value>) {
    let dir = tempfile::tempdir().expect("root");
    let root = dir.path();
    let work = root.join("work");
    std::fs::create_dir(&work).expect("workspace");
    let mut child = Command::new(env!("CARGO_BIN_EXE_rune"))
        .isolated_env()
        .env("HOME", root)
        .env("RUNE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("RUNE_PROVIDER", provider)
        .env("RUNE_BASE_URL", format!("{}/v1", server.address()))
        .env("RUNE_MODEL", "careful")
        .env("RUNE_API_KEY_ENV", "RUNE_REFUSAL_KEY")
        .env("RUNE_REFUSAL_KEY", "fixture-key")
        .current_dir(&work)
        .arg("--accessible")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("CLI");
    let mut input = child.stdin.take().expect("stdin");
    write!(input, "{lines}").expect("lines");
    drop(input);
    let output = child.wait_with_output().expect("output");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bodies = server
        .asked()
        .iter()
        .filter(|asked| asked.line().starts_with("POST "))
        .map(Asked::json)
        .collect();
    (stdout, bodies)
}

/// Takes the model out of a request, which is all that may differ.
fn without_model(body: &Value) -> (String, Value) {
    let mut rest = body.clone();
    let model = rest
        .as_object_mut()
        .and_then(|fields| fields.remove("model"))
        .expect("model");
    (model.as_str().expect("name").to_owned(), rest)
}

#[test]
fn a_refused_request_goes_to_another_model_unchanged() {
    let server = RouteServer::start(|asked| {
        if !asked.line().starts_with("POST ") {
            return Reply::missing();
        }
        if asked.json()["model"] == "careful" {
            return Reply::error(
                400,
                &json!({"error": {
                    "code": "content_filter",
                    "message": "The response was filtered.",
                    "innererror": {"content_filter_result": {"violence": {"filtered": true}}},
                }}),
            );
        }
        Reply::chat(&["Of course."], &json!({}))
    });
    let (stdout, bodies) = session(
        "chat_completions",
        &server,
        "sharpen the knife module\n/model open\n\n/quit\n",
    );
    for said in [
        "the provider refused this request on policy grounds (category: violence)",
        "/model picks another model; enter sends it the same message",
        "sending the same message to open",
        "Of course.",
    ] {
        assert!(stdout.contains(said), "missing {said:?} in\n{stdout}");
    }
    let [refused, sent] = bodies.as_slice() else {
        panic!("not retried, then sent once: {}", bodies.len());
    };
    let (refused, sent) = (without_model(refused), without_model(sent));
    assert_eq!((refused.0.as_str(), sent.0.as_str()), ("careful", "open"));
    assert_eq!(refused.1, sent.1);
}

#[test]
fn an_answer_that_ends_in_a_refusal_leaves_no_trace_in_the_next_request() {
    let server = RouteServer::start(|asked| {
        if !asked.line().starts_with("POST ") {
            return Reply::missing();
        }
        Reply::events(&[
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 9}}}),
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "text_delta", "text": "The first step"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta", "usage": {"output_tokens": 3},
                   "delta": {"stop_reason": "refusal",
                             "stop_details": {"type": "refusal", "category": "cyber"}}}),
            json!({"type": "message_stop"}),
        ])
    });
    let (stdout, bodies) = session("anthropic", &server, "check this parser\n/retry\n/quit\n");
    assert!(stdout.contains("(category: cyber)"), "{stdout}");
    assert_eq!(bodies.len(), 2, "never sent again unasked: {stdout}");
    assert_eq!(bodies[0], bodies[1]);
}

#[test]
fn an_editor_is_told_that_the_provider_refused_and_for_what() {
    // One declines before it answers, the other in its answer.
    for early in [true, false] {
        let server = RouteServer::start(move |_| {
            let filters = json!({"violence": {"filtered": true}});
            if early {
                return Reply::error(
                    400,
                    &json!({"error": {
                        "code": "content_filter",
                        "message": "The response was filtered.",
                        "innererror": {"content_filter_result": filters},
                    }}),
                );
            }
            Reply::events(&[
                json!({"choices": [{"index": 0, "delta": {"content": "The first step"}}]}),
                json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "content_filter",
                       "content_filter_results": filters}]}),
            ])
        });
        let root = tempfile::tempdir().expect("root");
        let mut command = editor::rune(root.path(), &format!("{}/v1", server.address()));
        command.arg("acp");
        let mut editor = Editor::over(command);
        let session = editor.open(root.path());
        let result = editor.say(3, &session, "sharpen the knife module");
        assert_eq!(result["stopReason"], "refusal", "{result}");
        let said = editor.text("agent_message_chunk");
        assert!(
            said.ends_with(
                "the provider refused this request on policy grounds (category: violence)"
            ),
            "{said}"
        );
        assert_eq!(said.starts_with("The first step\n\n"), !early, "{said}");
    }
}

/// Queueing a message needs keys.
#[cfg(windows)]
#[test]
fn a_message_queued_during_a_declined_turn_waits_for_the_user() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let queued = Arc::new(AtomicBool::new(false));
    let ready = Arc::clone(&queued);
    let first = RouteServer::start(move |asked| {
        if !asked.line().starts_with("POST ") {
            return Reply::missing();
        }
        while !ready.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        Reply::events(&[
            json!({"choices": [{"index": 0, "delta": {"content": "The first step"}}]}),
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "content_filter"}]}),
        ])
    });
    let second = RouteServer::start(|_| Reply::chat(&["Of course."], &json!({})));
    let home = two_providers::Home::new(&first, &second, "auto_upgrade = false");
    let mut console = two_providers::Keys::start(&home);
    console.submit("sharpen the knife module");
    console.see("tab send later");
    console.type_then("and then test it", "	");
    console.see("queued 1: and then test it");
    queued.store(true, Ordering::SeqCst);
    console.see("on policy grounds");
    console.see("models from 2 providers");
    // Leaving the list sends nothing: the message is back in the draft.
    console.press("");
    console.see("> and then test it");
    let asked = |server: &RouteServer| {
        let asked = server.asked();
        asked
            .iter()
            .filter(|asked| asked.line().starts_with("POST "))
            .count()
    };
    // One more key is answered only once the prompt waits for keys again.
    console.press("!");
    console.see("> and then test it!");
    assert_eq!((asked(&first), asked(&second)), (1, 0));
}

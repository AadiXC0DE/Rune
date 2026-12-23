//! When a provider's plan or usage limit is reached, the same conversation can
//! go on at another connected provider, and only when the user says so.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

#[path = "support/editor.rs"]
mod editor;
mod support;
use editor::Editor;
#[path = "support/two_providers.rs"]
mod two_providers;
use two_providers::Home;

use std::sync::atomic::{AtomicUsize, Ordering};

use rune_testkit::routes::{Asked, Reply, RouteServer};
use serde_json::{Value, json};

/// How an endpoint says that a plan is used up for the next hours.
fn used_up() -> Reply {
    Reply::error(
        429,
        &json!({"error": {
            "type": "usage_limit_reached",
            "message": "The usage limit has been reached",
            "resets_in_seconds": 12_000,
        }}),
    )
}

/// Reads one file, and then has the limit of its plan reached.
fn limited() -> RouteServer {
    limited_by(used_up)
}

fn limited_by(refusal: fn() -> Reply) -> RouteServer {
    RouteServer::start(move |asked| {
        if asked.path != "/v1/chat/completions" {
            return Reply::missing();
        }
        if asked.body.contains("\"role\":\"tool\"") {
            return refusal();
        }
        Reply::events(&[
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                "index":0,"id":"c","type":"function",
                "function":{"name":"read_file","arguments":r#"{"path":"f0.txt"}"#}
            }]}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ])
    })
}

fn answering() -> RouteServer {
    RouteServer::start(|asked| {
        if asked.path == "/v1/chat/completions" {
            Reply::chat(&["FROM THE SECOND"], &json!({}))
        } else {
            Reply::missing()
        }
    })
}

fn chats(server: &RouteServer) -> Vec<Asked> {
    server
        .asked()
        .into_iter()
        .filter(|asked| asked.path == "/v1/chat/completions")
        .collect()
}

/// The conversation of a request, without the instructions, which may name the
/// model.
fn conversation(asked: &Asked) -> Vec<Value> {
    asked.json()["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter(|message| message["role"] != "system")
        .cloned()
        .collect()
}

#[test]
fn a_run_names_the_command_that_goes_on_elsewhere() {
    let (first, second) = (limited(), answering());
    let home = Home::new(&first, &second, "");
    let output = home
        .command()
        .args(["ask", "read the file"])
        .output()
        .expect("ask");
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(1), "{said}");
    assert!(said.contains("the limit resets in 3 h 20 min"), "{said}");
    assert_eq!(chats(&first).len(), 2, "a used up plan is not asked again");
    assert!(chats(&second).is_empty(), "nothing is spent unasked");

    // What it says to type is typed as it stands.
    let command = said
        .split('`')
        .find(|part| part.starts_with("rune ask --resume"))
        .unwrap_or_else(|| panic!("no command in {said}"));
    let (flags, prompt) = command.split_once('"').expect("a quoted message");
    assert!(
        flags.ends_with("--provider second --model small "),
        "{flags}"
    );
    let output = home
        .command()
        .args(flags.split_whitespace().skip(1))
        .arg(prompt.trim_end_matches('"'))
        .output()
        .expect("ask");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "FROM THE SECOND"
    );
    let there = chats(&second);
    assert_eq!(there.len(), 1);
    assert!(there[0].body.contains("read the file"));
    assert!(there[0].body.contains("some words of file 0"));
}

#[test]
fn a_run_whose_first_request_is_refused_can_go_on_too() {
    let first = RouteServer::start(|_| used_up());
    let second = answering();
    let home = Home::new(&first, &second, "");
    let output = home
        .command()
        .args(["ask", "--json", "tell me more"])
        .output()
        .expect("ask");
    let result: Value = serde_json::from_slice(&output.stdout).expect("JSON");
    let hint = result["error_detail"]["hint"].as_str().expect("a hint");
    let id = hint
        .split_whitespace()
        .skip_while(|word| *word != "--resume")
        .nth(1)
        .unwrap_or_else(|| panic!("no session in {hint}"));
    let args = ["ask", "--resume", id, "--provider", "second", "go on"];
    let output = home.command().args(args).output().expect("ask");
    assert!(output.status.success(), "{output:?}");
    assert!(chats(&second)[0].body.contains("tell me more"));

    // Nothing is saved, so there is nothing to resume.
    let output = home
        .command()
        .args(["ask", "--no-save", "tell me more"])
        .output()
        .expect("ask");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(
        said.contains("add `--provider second --model small`"),
        "{said}"
    );
    assert!(!said.contains("--resume"), "{said}");
}

#[test]
fn a_session_sends_the_same_request_elsewhere_when_told_to() {
    let (first, second) = (limited(), answering());
    let home = Home::new(&first, &second, "");
    let shown = home.session("read the file\n/quit\n");
    for said in [
        "the limit resets in 3 h 20 min",
        "/model goes on with this conversation at second; enter tries first again",
    ] {
        assert!(shown.contains(said), "missing {said:?} in\n{shown}");
    }
    assert_eq!(chats(&first).len(), 2, "{shown}");
    assert!(chats(&second).is_empty(), "nothing is spent unasked");

    let (first, second) = (limited(), answering());
    let home = Home::new(&first, &second, "");
    let shown = home.session("read the file\n/model small\n\n/quit\n");
    assert!(shown.contains("FROM THE SECOND"), "{shown}");
    let (refused, there) = (chats(&first), chats(&second));
    assert_eq!((refused.len(), there.len()), (2, 1), "{shown}");
    assert_eq!(conversation(&refused[1]), conversation(&there[0]));
}

#[test]
fn a_session_with_one_provider_can_try_the_same_request_again() {
    let first = limited();
    let home = Home::new(&first, &first, "");
    std::fs::remove_file(home.root.path().join("state/connections.json")).expect("forgotten");
    let shown = home.session("read the file\n\n/quit\n");
    assert!(shown.contains("/connect adds a provider"), "{shown}");
    let sent = chats(&first);
    assert_eq!(sent.len(), 3, "{shown}");
    assert_eq!(sent[1].body, sent[2].body);
}

#[test]
fn a_limit_for_hours_is_told_where_there_is_somewhere_to_go() {
    // The same status and name as a short rate limit; only the time tells.
    let (first, second) = (
        limited_by(|| {
            Reply::error(
                429,
                &json!({"error": {"message": "Too many requests today", "resets_in_seconds": 12_000}}),
            )
        }),
        answering(),
    );
    let home = Home::new(&first, &second, "");
    let shown = home.session("read the file\n/quit\n");
    assert!(shown.contains("the limit resets in 3 h 20 min"), "{shown}");
    assert!(shown.contains("at second"), "{shown}");
    assert_eq!(chats(&first).len(), 2, "{shown}");
}

#[test]
fn a_short_rate_limit_is_retried_and_offers_nothing() {
    let asked = AtomicUsize::new(0);
    let first = RouteServer::start(move |_| {
        if asked.fetch_add(1, Ordering::SeqCst) == 0 {
            Reply::error(429, &json!({"error": {"message": "Slow down"}}))
        } else {
            Reply::chat(&["AFTER A WAIT"], &json!({}))
        }
    });
    let second = answering();
    let home = Home::new(&first, &second, "");
    let shown = home.session("hello\n/quit\n");
    assert!(shown.contains("AFTER A WAIT"), "{shown}");
    assert!(!shown.contains("goes on with this conversation"), "{shown}");
    assert!(chats(&second).is_empty());
}

#[test]
fn an_editor_is_pointed_at_its_model_list() {
    let (first, second) = (limited(), answering());
    let home = Home::new(&first, &second, "");
    let mut command = home.command();
    command.arg("acp");
    let mut editor = Editor::over(command);
    let session = editor.open(&home.root.path().join("project"));
    let prompt = json!({
        "sessionId": session, "prompt": [{"type": "text", "text": "read the file"}]
    });
    let answer = editor.answer_to(3, "session/prompt", &prompt);
    assert!(answer["error"].is_object(), "{answer}");
    let said = editor.text("agent_message_chunk");
    for part in [
        "The usage limit has been reached",
        "the limit resets in 3 h 20 min",
        "another connected provider (second)",
        "model list",
    ] {
        assert!(said.contains(part), "missing {part:?} in {said}");
    }
    assert!(chats(&second).is_empty(), "nothing is spent unasked");

    let choice = json!({"sessionId": session, "configId": "model", "value": "second::small"});
    editor.call(4, "session/set_config_option", &choice);
    editor.say(5, &session, "go on");
    let there = chats(&second);
    assert_eq!(there.len(), 1);
    assert!(there[0].body.contains("some words of file 0"));
}

/// The list and the question, which need keys.
#[cfg(windows)]
#[test]
fn the_list_opens_on_the_other_provider_and_only_a_yes_sends() {
    use std::time::Duration;
    use support::conpty::ConPty;

    const WAIT: Duration = Duration::from_secs(20);
    let (first, second) = (limited(), answering());
    let home = Home::new(&first, &second, "auto_upgrade = false");
    let command = home.command();
    let variables: Vec<(String, String)> = command
        .get_envs()
        .filter_map(|(name, value)| Some((name.to_str()?.to_owned(), value?.to_str()?.to_owned())))
        .chain(
            ["SystemRoot", "PATH"]
                .map(|name| (name.to_owned(), std::env::var(name).unwrap_or_default())),
        )
        .collect();
    let variables: Vec<(&str, &str)> = variables
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let mut console = ConPty::spawn(
        &[env!("CARGO_BIN_EXE_rune")],
        &variables,
        &home.root.path().join("project"),
        110,
        36,
    )
    .expect("the console starts");
    let see = |console: &mut ConPty, what: &str| {
        console
            .wait_for(what, WAIT)
            .unwrap_or_else(|message| panic!("{message}"))
    };
    see(&mut console, "session ");
    console.write(b"read the file").expect("type");
    see(&mut console, "> read the file");
    std::thread::sleep(Duration::from_millis(300));
    console.write(b"\r").expect("enter");
    // The model of the other provider is under the highlight, not the current.
    see(&mut console, "> small");
    console.write(b"\r").expect("enter");
    see(&mut console, "send the same message to small on second?");
    assert!(chats(&second).is_empty(), "sent before the answer");
    console.write(b"y").expect("yes");
    see(&mut console, "FROM THE SECOND");
    let (refused, there) = (chats(&first), chats(&second));
    assert_eq!((refused.len(), there.len()), (2, 1));
    assert_eq!(conversation(&refused[1]), conversation(&there[0]));
}

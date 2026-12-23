//! What a session has spent, where it is counted, and what a limit still
//! remembers when the conversation changes.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

#[path = "support/editor.rs"]
mod editor;
mod support;
use editor::Editor;
#[path = "support/two_providers.rs"]
mod two_providers;
use two_providers::Home;

use std::io::Write as _;
use std::process::Stdio;

use rune_testkit::routes::{Asked, Reply, RouteServer};
use serde_json::json;

/// Half a dollar for a session.
const LIMIT: &str = "[limits]\nsession_spend_cents = 50";

/// Answers every prompt for $0.301.
fn dear() -> RouteServer {
    RouteServer::start(|asked| {
        if asked.path != "/v1/chat/completions" {
            return Reply::missing();
        }
        Reply::chat(
            &["Answered."],
            &json!({"prompt_tokens": 30_000, "completion_tokens": 100}),
        )
    })
}

fn chats(server: &RouteServer) -> Vec<Asked> {
    server
        .asked()
        .into_iter()
        .filter(|asked| asked.path == "/v1/chat/completions")
        .collect()
}

/// Types these lines into a session that was saved before.
fn resumed(home: &Home, id: &str, lines: &str) -> String {
    let mut child = home
        .command()
        .args(["--accessible", "resume", id])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("rune");
    child
        .stdin
        .take()
        .expect("input")
        .write_all(lines.as_bytes())
        .expect("typed");
    let output = child.wait_with_output().expect("output");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The ids of the saved sessions.
fn sessions(home: &Home) -> Vec<String> {
    std::fs::read_dir(home.root.path().join("state/sessions"))
        .expect("sessions")
        .map(|entry| {
            let name = entry.expect("session").file_name();
            name.to_string_lossy().into_owned()
        })
        .collect()
}

#[test]
fn a_limit_counts_what_was_spent_before_a_rewind_and_a_new_session_starts_it_again() {
    let (first, second) = (dear(), dear());
    let home = Home::new(&first, &second, LIMIT);
    let shown = home.session(
        "one\ntwo\n/rewind 1 conversation\n/cost\n/budget\nthree\n/new\n/cost\nfour\n/cost\n/quit\n",
    );
    let sent: Vec<bool> = ["one", "two", "three", "four"]
        .iter()
        .map(|text| {
            chats(&first)
                .iter()
                .any(|asked| asked.body.contains(&format!("\"{text}\"")))
        })
        .collect();
    assert_eq!(sent, [true, true, false, true], "{shown}");
    // What is shown belongs to the branch: its one message, with its price.
    assert_eq!(
        shown
            .matches("spent $0.301000 this session (1 requests")
            .count(),
        2,
        "{shown}"
    );
    assert!(
        shown.contains("spend limit $0.500000; spent $0.602000"),
        "{shown}"
    );
    assert!(
        shown.contains("no requests have been made in this session yet"),
        "{shown}"
    );
}

#[test]
fn a_limit_counts_what_was_spent_before_another_session_was_opened() {
    let (first, second) = (dear(), dear());
    let home = Home::new(&first, &second, LIMIT);
    home.session("zero\n/quit\n");
    let earlier = sessions(&home)[0].clone();
    home.session("zero\n/quit\n");
    let other = sessions(&home)
        .into_iter()
        .find(|id| *id != earlier)
        .expect("two sessions");
    let before = chats(&first).len();

    let shown = resumed(
        &home,
        &other,
        &format!("one\ntwo\n/resume {earlier}\nthree\n/resume {other}\n/cost\n/quit\n"),
    );
    assert_eq!(chats(&first).len(), before + 2, "{shown}");
    // Back in the first one, what this process counted there is still known.
    assert!(
        shown.contains("spent at least $0.602000 this session (3 requests"),
        "{shown}"
    );

    // A new session starts the limit again, and going back to the one that
    // reached it does not make that one free.
    let shown = resumed(
        &home,
        &other,
        &format!("one\ntwo\n/new\nthree\n/resume {other}\nfour\n/quit\n"),
    );
    assert_eq!(chats(&first).len(), before + 5, "{shown}");
}

#[test]
fn an_editor_session_loaded_again_has_spent_what_it_spent() {
    let first = dear();
    let home = Home::new(&first, &first, LIMIT);
    let project = home.root.path().join("project");
    let mut command = home.command();
    command.arg("acp");
    let mut editor = Editor::over(command);
    let session = editor.open(&project);
    editor.say(3, &session, "one");
    editor.say(4, &session, "two");
    editor.load(&session, &project);
    let text = json!([{"type": "text", "text": "three"}]);
    let params = json!({"sessionId": session, "prompt": text});
    let answer = editor.answer_to(5, "session/prompt", &params);
    assert!(answer["error"].is_object(), "{answer}");
    assert_eq!(chats(&first).len(), 2);
}

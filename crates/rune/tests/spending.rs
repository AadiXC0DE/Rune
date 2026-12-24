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
use std::sync::atomic::{AtomicUsize, Ordering};

use rune_testkit::routes::{Asked, Reply, RouteServer};
use serde_json::{Value, json};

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

/// The tokens the log of the only session has, in and out.
fn logged(home: &Home) -> (u64, u64) {
    let ids = sessions(home);
    assert_eq!(ids.len(), 1, "{ids:?}");
    let dir = home.root.path().join("state/sessions").join(&ids[0]);
    let dir = camino::Utf8PathBuf::from_path_buf(dir).expect("utf8");
    let usage = rune_session::load_read_only(&dir).expect("log").usage;
    (usage.input_tokens, usage.output_tokens)
}

/// What the ledger has, in, out and in dollars.
fn ledger(home: &Home) -> (u64, u64, f64) {
    let output = home
        .command()
        .args(["usage", "export"])
        .output()
        .expect("export");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("a record"))
        .fold((0, 0, 0.0), |sum, record| {
            let count = |name: &str| record[name].as_u64().unwrap_or_default();
            let cost: f64 = record["total_cost"]
                .as_str()
                .map_or(0.0, |cost| cost.parse().expect("dollars"));
            (
                sum.0.saturating_add(count("input_tokens")),
                sum.1.saturating_add(count("output_tokens")),
                sum.2 + cost,
            )
        })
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
            .matches("spent $0.301000 this session (1 turn, 1 request,")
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
        shown.contains("spent at least $0.602000 this session (3 turns, 3 requests,"),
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

/// Each way of running a turn in the only session of a profile.
const HOSTS: [&str; 3] = ["terminal", "ask", "editor"];

/// Runs one turn over `prompt`, however it ends.
fn turn(home: &Home, host: &str, prompt: &str) {
    match host {
        "terminal" => {
            home.session(&format!("{prompt}\n/quit\n"));
        }
        "ask" => {
            home.command().args(["ask", prompt]).output().expect("ask");
        }
        _ => {
            let mut command = home.command();
            command.arg("acp");
            let mut editor = Editor::over(command);
            let session = editor.open(&home.root.path().join("project"));
            let text = json!([{"type": "text", "text": prompt}]);
            let params = json!({"sessionId": session, "prompt": text});
            editor.answer_to(3, "session/prompt", &params);
        }
    }
}

#[test]
fn a_turn_that_failed_is_counted_when_its_session_is_opened_again() {
    for host in HOSTS {
        let first = RouteServer::start(|asked| {
            if asked.path != "/v1/chat/completions" {
                return Reply::missing();
            }
            if asked.body.contains("\"role\":\"tool\"") {
                return Reply::error(400, &json!({"error": {"message": "broken"}}));
            }
            Reply::events(&[
                json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                    "index":0,"id":"c","type":"function",
                    "function":{"name":"read_file","arguments":r#"{"path":"f0.txt"}"#}
                }]}}]}),
                json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
                json!({"choices":[],"usage":{"prompt_tokens": 700, "completion_tokens": 7}}),
            ])
        });
        let home = Home::new(&first, &first, "");
        turn(&home, host, "read the file");
        assert_eq!(logged(&home), (700, 7), "{host}");
        let shown = resumed(&home, &sessions(&home)[0], "/cost\n/quit\n");
        assert!(
            shown.contains("cost unknown this session (1 turn, 1 request, 700 in, 7 out)"),
            "{host}: {shown}"
        );
    }
}

#[test]
fn the_log_counts_what_a_subagent_used() {
    for host in HOSTS {
        let first = RouteServer::start(|asked| {
            if asked.path != "/v1/chat/completions" {
                return Reply::missing();
            }
            let usage = json!({"prompt_tokens": 700, "completion_tokens": 7});
            let body = asked.json();
            let last = body["messages"].as_array().and_then(|all| all.last());
            if !last.is_some_and(|last| last["content"].to_string().contains("begin")) {
                return Reply::chat(&["Answered."], &usage);
            }
            let task = json!({"action": "run", "task": "CHILD look"}).to_string();
            Reply::events(&[
                json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                    "index":0,"id":"c","type":"function",
                    "function":{"name":"subagent","arguments":task}
                }]}}]}),
                json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
                json!({"choices":[],"usage":usage}),
            ])
        });
        let home = Home::new(&first, &first, "permission_mode = 'full-access'");
        turn(&home, host, "begin");
        assert_eq!(chats(&first).len(), 3, "{host}");
        assert_eq!(logged(&home), (2_100, 21), "{host}");
    }
}

#[test]
fn a_request_that_is_cut_off_is_counted() {
    // Reports the whole prompt at the start, as the vendor does, and then breaks
    // off once.
    for host in HOSTS {
        let asked = AtomicUsize::new(0);
        let server = RouteServer::start(move |request| {
            if request.method != "POST" {
                return Reply::missing();
            }
            let start = json!({"type": "message_start", "message": {
                "usage": {"input_tokens": 1_000, "output_tokens": 1}}});
            if asked.fetch_add(1, Ordering::SeqCst) == 0 {
                return Reply::events(&[start]);
            }
            Reply::events(&[
                start,
                json!({"type": "content_block_start", "index": 0,
                       "content_block": {"type": "text", "text": ""}}),
                json!({"type": "content_block_delta", "index": 0,
                       "delta": {"type": "text_delta", "text": "Done."}}),
                json!({"type": "content_block_stop", "index": 0}),
                json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
                       "usage": {"output_tokens": 5}}),
                json!({"type": "message_stop"}),
            ])
        });
        let home = Home::new(&server, &server, "");
        std::fs::remove_file(home.root.path().join("state/connections.json")).expect("forgotten");
        let config = camino::Utf8PathBuf::from_path_buf(home.root.path().join("config.toml"));
        rune_core::paths::write_private(
            &config.expect("utf8"),
            &format!(
                "provider = 'anthropic'\nbase_url = '{}/v1'\nanonymous = true\n\
                 [models.anthropic]\nid = 'm'\ncontext_window = 200000\n\
                 prices = {{ input = 10000000, output = 10000000 }}\n",
                server.address()
            ),
        )
        .expect("configuration");
        turn(&home, host, "hello");
        let sent = server.asked();
        let sent = sent.iter().filter(|request| request.method == "POST");
        assert_eq!(sent.count(), 2, "{host}");
        let (input, output, cost) = ledger(&home);
        assert_eq!((input, output), (2_000, 6), "{host}");
        assert!((cost - 0.020_06).abs() < 1e-9, "{host}: {cost}");
        assert_eq!(logged(&home), (2_000, 6), "{host}");
    }
}

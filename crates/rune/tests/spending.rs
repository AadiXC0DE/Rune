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
    let mut command = home.command();
    command.args(["--accessible", "resume", id]);
    shown_for(&mut command, lines)
}

/// What a session of plain lines shows for these.
fn shown_for(command: &mut std::process::Command, lines: &str) -> String {
    let mut child = command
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
            .matches("spent $0.30 this session (1 turn, 1 request,")
            .count(),
        2,
        "{shown}"
    );
    assert!(shown.contains("spend limit $0.50; spent $0.60"), "{shown}");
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
    // What it cost before it was opened counts, so the second message is refused.
    assert_eq!(chats(&first).len(), before + 1, "{shown}");
    assert!(
        shown.contains("spent $0.60 this session (3 turns, 2 requests,"),
        "{shown}"
    );

    // A new session starts the limit again, and going back to the one that
    // reached it does not make that one free.
    let shown = resumed(
        &home,
        &other,
        &format!("one\ntwo\n/new\nthree\n/resume {other}\nfour\n/quit\n"),
    );
    assert_eq!(chats(&first).len(), before + 2, "{shown}");
}

#[test]
fn a_session_opened_again_has_the_limit_and_the_cost_it_was_left_with() {
    let first = dear();
    let home = Home::new(&first, &first, "");
    let shown = home.session("/budget 0.50\none\n/cost\n/quit\n");
    let id = sessions(&home)[0].clone();
    let costs = |shown: &str| -> Vec<String> {
        shown
            .lines()
            .skip_while(|line| !line.contains(" this session ("))
            .take(3)
            .map(str::to_owned)
            .collect()
    };
    let before = costs(&shown);
    assert!(before[0].contains("spent $0.30 this session"), "{shown}");
    assert!(before[2].contains("budget $0.50: $0.20 left"), "{shown}");

    let shown = resumed(&home, &id, "/cost\ntwo\nthree\n/quit\n");
    assert_eq!(costs(&shown), before, "{shown}");
    assert!(
        shown.contains("this session goes on with large, auto, spend limit $0.50"),
        "{shown}"
    );
    assert_eq!(chats(&first).len(), 2, "{shown}");
    assert!(
        shown.contains("this session has spent about $0.60, which reaches its $0.50 limit"),
        "{shown}"
    );

    // Removing it lasts as well, and a branch takes both along.
    let shown = resumed(&home, &id, "/fork\nfour\n/budget off\nfour\n/quit\n");
    assert_eq!(chats(&first).len(), 3, "{shown}");
    let branch = sessions(&home)
        .into_iter()
        .find(|session| *session != id)
        .expect("a branch");
    let shown = resumed(&home, &branch, "/budget\n/quit\n");
    assert!(shown.contains("no spend limit; spent $0.90"), "{shown}");
}

#[test]
fn an_editor_is_held_to_what_a_session_spent_before() {
    let first = dear();
    let home = Home::new(&first, &first, "");
    home.session("/budget 0.50\none\ntwo\n/quit\n");
    assert_eq!(chats(&first).len(), 2);
    let project = home.root.path().join("project");
    let mut command = home.command();
    command.arg("acp");
    let mut editor = Editor::over(command);
    editor.open(&project);
    let id = sessions(&home)
        .into_iter()
        .find(|id| {
            let dir = home.root.path().join("state/sessions").join(id);
            let dir = camino::Utf8PathBuf::from_path_buf(dir).expect("utf8");
            rune_session::load_read_only(&dir).is_ok_and(|state| state.usage.input_tokens > 0)
        })
        .expect("the session");
    editor.load(&json!(id), &project);
    let text = json!([{"type": "text", "text": "three"}]);
    let params = json!({"sessionId": id, "prompt": text});
    let answer = editor.answer_to(5, "session/prompt", &params);
    let error = answer["error"]["message"].as_str().unwrap_or_default();
    assert!(error.contains("which reaches its $0.50 limit"), "{answer}");
    assert_eq!(chats(&first).len(), 2);
}

#[test]
fn a_limit_that_cannot_be_kept_is_said_to_be_none() {
    let does_nothing = "the spending limit does nothing while no price is known for ";
    let first = dear();
    let unlisted = |home: &Home, lines: &str| {
        let mut command = home.command();
        command.env("RUNE_MODEL", "unlisted").arg("--accessible");
        shown_for(&mut command, lines)
    };
    let home = Home::new(&first, &first, "");
    let shown = unlisted(&home, "/budget 0.05\none\n/quit\n");
    assert!(
        shown.contains(&format!(
            "{does_nothing}unlisted; declare one under [models.first] in config.toml"
        )),
        "{shown}"
    );
    assert_eq!(shown.matches(does_nothing).count(), 1, "{shown}");

    let home = Home::new(&first, &first, LIMIT);
    let shown = unlisted(&home, "one\n/quit\n");
    assert_eq!(shown.matches(does_nothing).count(), 1, "{shown}");
    let mut ask = home.command();
    ask.env("RUNE_MODEL", "unlisted").args(["ask", "hello"]);
    let output = ask.output().expect("ask");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{said}");
    assert_eq!(said.matches(does_nothing).count(), 1, "{said}");

    // One that can be kept is not spoken of, until another model is taken.
    let home = Home::new(&first, &first, LIMIT);
    let shown = home.session("one\n/quit\n");
    assert!(!shown.contains(does_nothing), "{shown}");
    let shown = home.session("/model unlisted\ntwo\n/quit\n");
    assert_eq!(shown.matches(does_nothing).count(), 1, "{shown}");
}

#[test]
fn an_amount_is_written_the_same_way_everywhere() {
    let first = dear();
    let home = Home::new(&first, &first, "");
    let shown = home.session("one\n/cost\n/quit\n");
    let usage = home.command().arg("usage").output().expect("usage");
    let usage = String::from_utf8_lossy(&usage.stdout).into_owned();
    assert!(usage.contains("Cost:     $0.30\n"), "{usage}");
    assert!(usage.contains(", cost $0.30\n"), "{usage}");
    assert!(shown.contains("spent $0.30 this session"), "{shown}");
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
            shown.contains("spent $0.0071 this session (1 turn, 1 request, 700 in, 7 out)"),
            "{host}: {shown}"
        );
    }
}

/// Hands what `begin` asks to a subagent. Each of the three requests costs $0.00707.
fn delegating() -> RouteServer {
    RouteServer::start(|asked| {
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
    })
}

#[test]
fn a_turn_costs_what_its_subagents_cost_as_well() {
    let first = delegating();
    let home = Home::new(&first, &first, "permission_mode = 'full-access'");
    let shown = home.session("begin\n/cost\n/quit\n");
    assert_eq!(chats(&first).len(), 3, "{shown}");
    assert!(shown.contains("spent $0.02 this session"), "{shown}");
    let summary = shown
        .lines()
        .find(|line| line.starts_with("Summary: "))
        .expect("the line of the turn");
    assert!(summary.contains("$0.02"), "{shown}");
}

#[test]
fn the_log_counts_what_a_subagent_used() {
    for host in HOSTS {
        let first = delegating();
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

/// What the server says of a prompt it does not carry out.
fn refused(editor: &mut Editor, session: &Value, text: &str) -> Value {
    let text = json!([{"type": "text", "text": text}]);
    let params = json!({"sessionId": session, "prompt": text});
    let answer = editor.answer_to(90, "session/prompt", &params);
    assert!(answer["error"].is_object(), "{answer}");
    answer["error"].clone()
}

#[test]
fn a_limit_given_for_an_editor_comes_before_the_one_of_the_session() {
    let first = dear();
    for budget in ["off", "5"] {
        let home = Home::new(&first, &first, "");
        home.session(&format!("one\n/budget {budget}\n/quit\n"));
        let before = chats(&first).len();
        let mut command = home.command();
        command.args(["--limit", "session_spend_cents=10", "acp"]);
        let mut editor = Editor::over(command);
        let id = json!(sessions(&home)[0]);
        editor.load(&id, &home.root.path().join("project"));
        let error = refused(&mut editor, &id, "two").to_string();
        assert!(error.contains("which reaches its $0.10 limit"), "{error}");
        assert_eq!(chats(&first).len(), before, "{budget}");
    }

    // Raising the setting does nothing for a session with a limit of its own.
    let home = Home::new(&first, &first, "[limits]\nsession_spend_cents = 1000");
    home.session("one\n/budget 0.20\n/quit\n");
    let mut command = home.command();
    command.arg("acp");
    let mut editor = Editor::over(command);
    let id = json!(sessions(&home)[0]);
    editor.load(&id, &home.root.path().join("project"));
    let error = refused(&mut editor, &id, "two").to_string();
    assert!(error.contains("raise it with /budget"), "{error}");
}

#[test]
fn a_copy_made_in_an_editor_goes_on_with_what_was_spent() {
    let first = dear();
    let home = Home::new(&first, &first, LIMIT);
    let project = home.root.path().join("project");
    let start = || {
        let mut command = home.command();
        command.arg("acp");
        Editor::over(command)
    };
    let mut editor = start();
    let session = editor.open(&project);
    editor.say(3, &session, "one");
    editor.say(4, &session, "two");
    let copy = editor.call(5, "_rune/session/fork", &json!({"sessionId": session}));
    let copy = copy["sessionId"].clone();
    let error = refused(&mut editor, &copy, "three").to_string();
    assert!(error.contains("spent about $0.60"), "{error}");
    drop(editor);

    // Opened later it still does.
    let mut editor = start();
    editor.load(&copy, &project);
    let error = refused(&mut editor, &copy, "three").to_string();
    assert!(error.contains("spent about $0.60"), "{error}");
    assert_eq!(chats(&first).len(), 2);
}

/// Goes on with the latest session by `command`, and returns the exit code and the result.
fn gone_on(home: &Home, command: &[&str], prompt: &str) -> (Option<i32>, Value) {
    let output = home
        .command()
        .args(command)
        .args(["--json", "-c", prompt])
        .output()
        .expect("ask");
    let result = serde_json::from_slice(&output.stdout);
    (
        output.status.code(),
        result.unwrap_or_else(|_| panic!("{output:?}")),
    )
}

#[test]
fn a_run_is_held_to_the_limit_of_the_session_it_goes_on_with() {
    let first = dear();
    let home = Home::new(&first, &first, "");
    home.session("/budget 0.50\none\n/quit\n");
    // What is left is there to be used.
    let (code, result) = gone_on(&home, &["ask"], "two");
    assert_eq!((code, chats(&first).len()), (Some(0), 2), "{result}");

    let tokens = logged(&home);
    let (code, result) = gone_on(&home, &["ask", "--max-cost", "9"], "three");
    assert_eq!((code, chats(&first).len()), (Some(3), 2), "{result}");
    assert_eq!(result["stop_reason"], "spend_limit", "{result}");
    assert_eq!(result["error_code"], "limit_exceeded", "{result}");
    let error = result["error"].as_str().unwrap_or_default();
    assert!(error.contains("which reaches its $0.50 limit"), "{result}");
    // The session is as it was, and says that it stopped nowhere.
    let output = home.command().args(["ask", "-c", "three"]).output();
    let output = output.expect("ask");
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains("spend limit $0.50"), "{said}");
    assert!(said.contains("raise it there with /budget"), "{said}");
    assert_eq!(logged(&home), tokens);

    // One given for the run takes its place, and so does one set in the session.
    let given = ["--limit", "session_spend_cents=1000", "ask"];
    let (code, result) = gone_on(&home, &given, "four");
    assert_eq!((code, chats(&first).len()), (Some(0), 3), "{result}");
    assert!(!chats(&first)[2].body.contains("three"), "{result}");
    let id = sessions(&home)[0].clone();
    resumed(&home, &id, "/budget off\n/quit\n");
    let (code, result) = gone_on(&home, &["ask"], "five");
    assert_eq!((code, chats(&first).len()), (Some(0), 4), "{result}");
}

#[test]
fn a_run_stops_where_its_session_reaches_the_limit() {
    let first = RouteServer::start(|asked| {
        if asked.path != "/v1/chat/completions" {
            return Reply::missing();
        }
        let (delta, finish) = if asked.body.contains("read on") {
            let call = json!({"name": "read_file", "arguments": "{\"path\":\"f0.txt\"}"});
            let calls = json!([{
                "index": 0, "id": format!("call-{}", asked.body.len()), "type": "function",
                "function": call,
            }]);
            (json!({"tool_calls": calls}), "tool_calls")
        } else {
            (json!({"content": "Answered."}), "stop")
        };
        Reply::events(&[
            json!({"choices": [{"index": 0, "delta": delta}]}),
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": finish}]}),
            json!({"choices": [], "usage": {"prompt_tokens": 30_000, "completion_tokens": 100}}),
        ])
    });
    let home = Home::new(&first, &first, "");
    home.session("/budget 0.70\none\n/quit\n");
    let (code, result) = gone_on(&home, &["ask"], "read on");
    assert_eq!((code, chats(&first).len()), (Some(3), 3), "{result}");
    assert_eq!(result["stop_reason"], "spend_limit", "{result}");
    let error = result["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("this session has spent about $0.90"),
        "{result}"
    );
}

//! A conversation goes on when another model is chosen, of another provider
//! too, and fits what that model can read.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

#[path = "support/editor.rs"]
mod editor;
mod support;
use editor::Editor;
#[path = "support/two_providers.rs"]
mod two_providers;
use two_providers::Home;

use rune_testkit::routes::{Asked, Reply, RouteServer};
use serde_json::{Value, json};

/// Bytes a request to the small model may have: its window is 20,000 tokens.
const SMALL_BYTES: usize = 80_000;

const SUMMARY: &str = "## Goal\n- read the files\n## Constraints\n- none\n## Decisions\n- none\n## State\n### Done\n- read six files\n### In progress\n- none\n### Blocked\n- none\n## Next steps\n- answer\n## Files that matter\n- f1.txt\n## Facts to keep\n- SUMMARY OF THE LARGE MODEL";

fn is_summary(asked: &Asked) -> bool {
    asked
        .body
        .contains("Reply with text only and call no tools")
}

/// A server that reads `files` files one after the other in the first turn and
/// answers every other prompt at once.
fn server(files: usize) -> RouteServer {
    server_counting(files, json!({}))
}

/// [`server`], reporting `usage` for each request.
fn server_counting(files: usize, usage: Value) -> RouteServer {
    RouteServer::start(move |asked| {
        if asked.path != "/v1/chat/completions" {
            return Reply::missing();
        }
        if is_summary(asked) {
            return Reply::chat(&[SUMMARY], &usage);
        }
        let read = asked.body.matches("\"role\":\"tool\"").count();
        if read >= files || asked.body.contains("conversation-checkpoint") {
            return Reply::chat(&["Answered."], &usage);
        }
        Reply::events(&[
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                "index":0,"id":format!("c{read}"),"type":"function",
                "function":{"name":"read_file","arguments":format!(r#"{{"path":"f{read}.txt"}}"#)}
            }]}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":usage}),
        ])
    })
}

fn chats(server: &RouteServer) -> Vec<Asked> {
    server
        .asked()
        .into_iter()
        .filter(|asked| asked.path == "/v1/chat/completions")
        .collect()
}

fn model(asked: &Asked) -> Value {
    asked.json()["model"].clone()
}

#[test]
fn a_session_shortens_the_conversation_before_a_smaller_model_reads_it() {
    let (first, second) = (server(6), server(6));
    let home = Home::new(&first, &second, "");
    let shown = home.session("read the files\n/model small\ngo on\n/quit\n");
    let summaries: Vec<Asked> = chats(&first).into_iter().filter(is_summary).collect();
    assert_eq!(summaries.len(), 1, "{shown}");
    assert_eq!(model(&summaries[0]), "large");
    let there = chats(&second);
    assert_eq!(there.len(), 1, "{shown}");
    assert_eq!(model(&there[0]), "small");
    assert!(there[0].body.len() < SMALL_BYTES, "{}", there[0].body.len());
    assert!(
        there[0].body.contains("SUMMARY OF THE LARGE MODEL"),
        "{}",
        there[0].body
    );
}

#[test]
fn a_conversation_that_fits_moves_as_it_is() {
    let (first, second) = (server(1), server(1));
    let home = Home::new(&first, &second, "");
    let shown = home.session("read the file\n/model small\ngo on\n/quit\n");
    assert!(!chats(&first).iter().any(is_summary), "{shown}");
    let there = chats(&second);
    assert_eq!(there.len(), 1, "{shown}");
    assert!(there[0].body.contains("some words of file 0"));
}

/// A server whose model changes a file with a command, which a reviewer sees
/// first, and then ends its turn.
fn marking_server() -> RouteServer {
    RouteServer::start(|asked| {
        let reply = |text: &str| Reply::chat(&[text], &json!({}));
        if asked.path != "/v1/chat/completions" {
            return Reply::missing();
        }
        if !asked.body.contains("\"tools\"") {
            return reply("clear");
        }
        if asked.body.contains("\"role\":\"tool\"") {
            return reply("Done.");
        }
        Reply::events(&[
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                "index":0,"id":"c","type":"function",
                "function":{"name":"shell","arguments":r#"{"action":"run","command":"echo x >> f0.txt"}"#}
            }]}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ])
    })
}

#[test]
fn helper_models_of_the_provider_left_behind_are_not_asked_of_the_next() {
    let (first, second) = (server(0), marking_server());
    let home = Home::new(
        &first,
        &second,
        "review_model = 'large'\ncompaction_model = 'large'",
    );
    let shown = home.session("/model small\nadd a mark\n/quit\n");
    assert!(
        shown.contains("review_model large is not known to be served by second"),
        "{shown}"
    );
    let asked = chats(&second);
    assert!(
        asked.iter().any(|asked| !asked.body.contains("\"tools\"")),
        "nothing was reviewed: {shown}"
    );
    assert!(asked.iter().all(|asked| model(asked) == "small"), "{shown}");
    // The next session starts on the second provider, and says so again.
    let shown = home.session("add a mark\n/quit\n");
    assert!(
        shown.contains("review_model large is not known to be served by second"),
        "{shown}"
    );
    assert!(
        chats(&second).iter().all(|asked| model(asked) == "small"),
        "{shown}"
    );
}

#[test]
fn a_run_without_a_session_sets_aside_helper_models_left_behind_too() {
    let (first, second) = (server(0), marking_server());
    let home = Home::new(&first, &second, "review_model = 'large'");
    home.session("/model small\n/quit\n");
    let output = home
        .command()
        .args(["ask", "add a mark"])
        .output()
        .expect("rune ask");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(
        said.contains("review_model large is not known to be served by second"),
        "{said}"
    );
    let asked = chats(&second);
    assert!(
        asked.iter().any(|asked| !asked.body.contains("\"tools\"")),
        "nothing was reviewed: {said}"
    );
    assert!(asked.iter().all(|asked| model(asked) == "small"), "{said}");
    assert!(chats(&first).is_empty());
}

fn option(state: &Value, id: &str) -> Value {
    state["configOptions"]
        .as_array()
        .expect("options")
        .iter()
        .find(|option| option["id"] == id)
        .cloned()
        .expect("the option")
}

#[test]
fn an_editor_session_moves_to_another_provider_and_stays_there() {
    let (first, second) = (server(6), server(6));
    let home = Home::new(&first, &second, "review_model = 'large'");
    let project = home.root.path().join("project");
    let mut command = home.command();
    command.arg("acp");
    let mut editor = Editor::over(command);
    let opened = editor.call(2, "session/new", &json!({"cwd": project, "mcpServers": []}));
    let session = opened["sessionId"].clone();
    let models = option(&opened, "model");
    assert_eq!(models["currentValue"], "first::large");
    let offered: Vec<&Value> = models["options"]
        .as_array()
        .expect("models")
        .iter()
        .map(|model| &model["value"])
        .collect();
    assert_eq!(offered, ["first::large", "second::small"]);
    editor.say(3, &session, "read the files");
    let sent = chats(&first).len();

    let choose = |value: &str| json!({"sessionId": session, "configId": "model", "value": value});
    let moved = editor.call(4, "session/set_config_option", &choose("second::small"));
    assert_eq!(option(&moved, "model")["currentValue"], "second::small");
    assert_eq!(chats(&first).len(), sent, "choosing a model sends nothing");
    editor.say(5, &session, "go on");
    assert!(
        editor
            .text("agent_message_chunk")
            .contains("review_model large is not known to be served by second"),
        "{:?}",
        editor.updates
    );
    let last = chats(&first).pop().expect("the summary");
    assert!(is_summary(&last), "{}", last.body);
    let there = chats(&second);
    assert_eq!(there.len(), 1);
    assert_eq!(model(&there[0]), "small");
    assert!(there[0].body.contains("SUMMARY OF THE LARGE MODEL"));
    assert!(there[0].body.len() < SMALL_BYTES);
    drop(editor);

    // Opened again, it goes on where it was.
    let mut command = home.command();
    command.arg("acp");
    let mut editor = Editor::over(command);
    editor.load(&session, &project);
    editor.say(3, &session, "and on");
    let there = chats(&second);
    assert_eq!(there.len(), 2);
    assert_eq!(model(&there[1]), "small");
    drop(editor);

    // Without that provider it goes on with the one in use, and says so.
    let sent = chats(&first).len();
    std::fs::remove_file(home.root.path().join("state/connections.json")).expect("forgotten");
    let mut command = home.command();
    command.arg("acp");
    let mut editor = Editor::over(command);
    editor.load(&session, &project);
    editor.say(3, &session, "once more");
    assert_eq!(chats(&second).len(), 2);
    let here = chats(&first);
    assert_eq!(here.len(), sent.saturating_add(1));
    assert_eq!(model(&here[sent]), "large");
    assert!(
        editor
            .text("agent_message_chunk")
            .contains("this session was on second, which is not connected now"),
        "{:?}",
        editor.updates
    );
}

/// A usage of 30,100 tokens: $0.301 at the first provider and $0.0301 at the
/// second.
fn each_request() -> Value {
    json!({"prompt_tokens": 30_000, "completion_tokens": 100})
}

/// The one summary in the ledger: its provider, its model and what it cost.
fn summary_record(home: &Home) -> (Value, Value, f64) {
    let output = home
        .command()
        .args(["usage", "export"])
        .output()
        .expect("export");
    let summaries: Vec<Value> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("a record"))
        .filter(|record| record["helper"] == "compaction")
        .collect();
    assert_eq!(summaries.len(), 1, "{output:?}");
    let cost = summaries[0]["total_cost"].as_str().expect("a cost");
    (
        summaries[0]["provider"].clone(),
        summaries[0]["model"].clone(),
        cost.parse().expect("dollars"),
    )
}

#[test]
fn a_summary_costs_what_the_provider_that_wrote_it_asks() {
    let (first, second) = (
        server_counting(6, each_request()),
        server_counting(6, each_request()),
    );
    let home = Home::new(&first, &second, "");
    let shown = home.session("read the files\n/model small\ngo on\n/cost\n/quit\n");
    let (provider, model, cost) = summary_record(&home);
    assert_eq!((provider, model), (json!("first"), json!("large")));
    assert!((cost - 0.301).abs() < 1e-9, "{cost}");
    // Seven steps and the summary there, one answer here.
    assert!(shown.contains("spent $2.438100 this session"), "{shown}");
}

#[test]
fn an_editor_prices_a_summary_at_the_provider_that_wrote_it() {
    let (first, second) = (
        server_counting(6, each_request()),
        server_counting(6, each_request()),
    );
    let home = Home::new(&first, &second, "");
    let project = home.root.path().join("project");
    let mut command = home.command();
    command.arg("acp");
    let mut editor = Editor::over(command);
    let opened = editor.call(2, "session/new", &json!({"cwd": project, "mcpServers": []}));
    let session = opened["sessionId"].clone();
    editor.say(3, &session, "read the files");
    let choice = json!({"sessionId": session, "configId": "model", "value": "second::small"});
    editor.call(4, "session/set_config_option", &choice);
    editor.say(5, &session, "go on");
    let state = editor.call(6, "_rune/session/state", &json!({"sessionId": session}));
    assert_eq!(state["usage"]["costUsd"], "2.438100", "{state}");
    drop(editor);
    let (provider, model, cost) = summary_record(&home);
    assert_eq!((provider, model), (json!("first"), json!("large")));
    assert!((cost - 0.301).abs() < 1e-9, "{cost}");
}

/// Asking while the session goes on needs keys.
#[cfg(windows)]
#[test]
fn an_answer_on_the_side_counts_where_it_was_given() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let usage = || json!({"prompt_tokens": 1_000, "completion_tokens": 0});
    let moved = Arc::new(AtomicBool::new(false));
    let there = Arc::clone(&moved);
    let first = RouteServer::start(move |asked| {
        // Answered only once the other provider had a message.
        while asked.body.contains("<side_question>") && !there.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        Reply::chat(&["FROM THE FIRST"], &usage())
    });
    let second = RouteServer::start(move |asked| {
        if asked.path == "/v1/chat/completions" {
            moved.store(true, Ordering::SeqCst);
        }
        Reply::chat(&["FROM THE SECOND"], &usage())
    });
    let home = Home::new(&first, &second, "auto_upgrade = false");
    let mut console = two_providers::Keys::start(&home);
    console.submit("/btw what is this?");
    console.see("asking on the side");
    console.submit("/model small");
    console.see("model set to small on second");
    console.submit("go on");
    console.see("FROM THE SECOND");
    console.see("FROM THE FIRST");
    let count = || {
        let output = home
            .command()
            .args(["usage", "export"])
            .output()
            .expect("usage");
        let mut counted: Vec<(String, String, String)> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("record"))
            .map(|record| {
                let text = |name: &str| record[name].as_str().unwrap_or_default().to_owned();
                (text("provider"), text("model"), text("total_cost"))
            })
            .collect();
        counted.sort();
        counted
    };
    // An answer is on the screen before its turn has ended and is counted.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut counted = count();
    while counted.len() < 2 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
        counted = count();
    }
    // A thousand tokens at ten dollars a million, and at one.
    let expected = [
        ("first", "large", "0.010000"),
        ("second", "small", "0.001000"),
    ];
    assert_eq!(
        counted,
        expected.map(|(a, b, c)| (a.to_owned(), b.to_owned(), c.to_owned()))
    );
}

#[test]
fn a_child_goes_on_with_the_model_its_session_moved_to() {
    // Each provider starts a child when asked to `begin` and to `go on`.
    let provider = |name: &'static str| {
        RouteServer::start(move |asked| {
            let usage = json!({"prompt_tokens": 100, "completion_tokens": 5});
            if !asked.path.ends_with("/chat/completions") {
                return Reply::chat(&[], &usage);
            }
            let body: Value = serde_json::from_str(&asked.body).expect("body");
            let messages = body["messages"].as_array().expect("messages");
            let last = messages.last().expect("message");
            let said = last["content"].to_string();
            let start = |arguments: Value| {
                let call = json!({
                    "index": 0, "id": "call", "type": "function",
                    "function": {"name": "subagent", "arguments": arguments.to_string()},
                });
                let choice = |delta: Value, finish: Value| json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]});
                Reply::events(&[
                    choice(json!({"tool_calls": [call]}), Value::Null),
                    choice(json!({}), json!("tool_calls")),
                    json!({"choices": [], "usage": usage}),
                ])
            };
            if last["role"] == "user" && said.contains("begin") {
                start(json!({"action": "run", "task": "CHILD look"}))
            } else if last["role"] == "user" && said.contains("go on") {
                start(json!({"action": "run", "task": "CHILD more", "continue": "child-1"}))
            } else {
                Reply::chat(&[&format!("ANSWER-OF-{name}")], &usage)
            }
        })
    };
    let (first, second) = (provider("FIRST"), provider("SECOND"));
    let home = Home::new(&first, &second, "");
    let project = home.root.path().join("project");
    let of_child = |server: &RouteServer| -> Vec<Asked> {
        chats(server)
            .into_iter()
            .filter(|asked| asked.body.contains(":\"CHILD"))
            .collect()
    };
    let check = |from: usize| {
        let there = of_child(&second);
        assert_eq!(there.len(), from + 1);
        let asked = &there[from];
        assert_eq!(model(asked), "small");
        assert!(asked.body.contains("CHILD look"), "{}", asked.body);
        assert!(asked.body.contains("ANSWER-OF-FIRST"), "{}", asked.body);
    };

    let mut command = home.command();
    command.arg("acp");
    let mut editor = Editor::over(command);
    let session = editor.open(&project);
    editor.say(3, &session, "begin");
    assert_eq!(model(&of_child(&first)[0]), "large");
    let choice = json!({"sessionId": session, "configId": "model", "value": "second::small"});
    editor.call(4, "session/set_config_option", &choice);
    editor.say(5, &session, "go on");
    check(0);
}

#[test]
fn every_connected_provider_is_listed_and_its_key_removed_by_name() {
    let (first, second) = (
        RouteServer::start(|_| Reply::missing()),
        RouteServer::start(|_| Reply::missing()),
    );
    let home = Home::new(&first, &second, "");
    for provider in ["openai", "moonshot"] {
        home.store_key(provider);
    }
    let auth = |args: &[&str]| {
        let output = home
            .command()
            .arg("auth")
            .args(args)
            .output()
            .expect("rune");
        let shown = [output.stdout, output.stderr]
            .map(|shown| String::from_utf8_lossy(&shown).into_owned())
            .concat();
        assert!(!shown.contains(two_providers::STORED_KEY), "{shown}");
        (output.status.success(), shown)
    };
    let (_, listed) = auth(&[]);
    assert!(listed.starts_with("provider  first"), "{listed}");
    for line in [
        "  moonshot  set (18 characters, from the profile file)",
        "  openai    set (18 characters, from the profile file)",
        "  second    anonymous",
    ] {
        assert!(listed.contains(line), "{line}: {listed}");
    }
    let (_, json) = auth(&["--json"]);
    let json: Value = serde_json::from_str(&json).expect("JSON");
    assert_eq!(json["also_connected"].as_array().map(Vec::len), Some(3));

    // By its name, or by another name it answers to.
    for (named, provider) in [("OpenAI", "openai"), ("kimi", "moonshot")] {
        let (removed, said) = auth(&["logout", named]);
        assert!(removed, "{said}");
        let line = format!("removed the stored credential for {provider}");
        assert!(said.contains(&line), "{said}");
        assert!(!auth(&[]).1.contains(provider), "{provider} is still there");
    }
    let (again, said) = auth(&["logout", "openai"]);
    assert!(again && said.contains("no credential was stored"), "{said}");
    let (mistyped, said) = auth(&["logout", "opnai"]);
    assert!(!mistyped, "{said}");
}

/// An editor shows the models before the first prompt and starts in the one it
/// remembers, whichever connected provider serves it.
#[test]
fn an_editor_starts_a_session_on_the_model_it_chose() {
    let (first, second) = (server(0), server(0));
    let home = Home::new(&first, &second, "");
    let mut command = home.command();
    command.arg("acp");
    let mut editor = Editor::over(command);
    let folder = home.root.path().join("project");
    let offered = editor.call(2, "session/options", &json!({"cwd": folder}));
    let models = offered["configOptions"][0]["options"].to_string();
    assert!(models.contains("second::small"), "{models}");
    let opened = editor.call(
        3,
        "session/new",
        &json!({"cwd": folder, "mcpServers": [], "configOptions": [
            {"configId": "model", "value": "second::small"},
        ]}),
    );
    assert_eq!(opened["configOptions"][0]["currentValue"], "second::small");
    editor.prompt(4, &opened["sessionId"]);
    drop(editor);
    assert_eq!((chats(&first).len(), chats(&second).len()), (0, 1));
}

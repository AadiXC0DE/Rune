//! An editor session follows the same permission rules as the terminal, runs
//! what is approved on every host, and is whole again when it is reopened.

#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;
#[path = "support/editor.rs"]
mod editor;
use editor::{Editor, TIMEOUT};

use std::process::Command;

use rune_testkit::routes::{Reply, RouteServer};
use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::{Value, json};

fn shell(id: &str, command: &str) -> Turn {
    let arguments = json!({"action": "run", "command": command});
    Turn::call(id, "shell", &arguments.to_string())
}

/// The results of the calls so far, from the newest request.
fn results(provider: &ScriptedProvider) -> Vec<String> {
    let requests = provider.requests();
    let body: Value =
        serde_json::from_str(&requests.last().expect("a request").body).expect("request body");
    body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].to_string())
        .collect()
}

#[test]
fn an_editor_session_applies_shipped_and_configured_rules_and_runs_what_is_approved() {
    let root = tempfile::tempdir().expect("temporary directory");
    let workspace = root.path().join("project");
    std::fs::create_dir(&workspace).expect("workspace");
    std::fs::write(workspace.join("notes.txt"), "note text\n").expect("notes");
    let provider = ScriptedProvider::start(vec![
        Turn::call("read", "read_file", r#"{"path":"notes.txt"}"#),
        Turn::call(
            "write",
            "write_file",
            r#"{"path":"new.txt","content":"new\n"}"#,
        ),
        shell("list", "ls"),
        shell("denied", "mkdir refused"),
        // Every sandbox leaves this to the reviewer, and it leaves it to the user.
        shell("asked", "echo more >> notes.txt"),
        Turn::text("caution: FIXTURE_HOLD"),
        Turn::text("done"),
        Turn::text("nothing checks it"),
    ]);
    let mut editor = Editor::start(
        root.path(),
        &provider,
        "[[permission.rules]]\ntool = \"shell\"\nmatch = \"mkdir refused\"\ndecision = \"deny\"\n",
    );
    let session = editor.open(&workspace);
    editor.prompt(3, &session);

    let results = results(&provider);
    assert_eq!(
        editor.asked,
        ["Running echo more >> notes.txt"],
        "{results:?}"
    );
    assert!(results[0].contains("note text"), "{results:?}");
    assert!(workspace.join("new.txt").is_file(), "{results:?}");
    assert!(results[2].contains("notes.txt"), "{results:?}");
    assert!(!workspace.join("refused").exists(), "{results:?}");
    // The client can tell which call it was asked about.
    assert_eq!(editor.asked_ids.len(), 1);
    assert!(
        editor.ran_ids.contains(&editor.asked_ids[0]),
        "asked about {:?}, ran {:?}",
        editor.asked_ids,
        editor.ran_ids
    );
    // The approved command ran, on a host without a sandbox too.
    let notes = std::fs::read_to_string(workspace.join("notes.txt")).expect("notes");
    assert!(notes.contains("more"), "{results:?}");
}

#[test]
fn a_mode_the_client_chooses_brings_its_own_rules() {
    let root = tempfile::tempdir().expect("temporary directory");
    let workspace = root.path().join("project");
    std::fs::create_dir(&workspace).expect("workspace");
    let provider = ScriptedProvider::start(vec![
        shell("auto", "ls"),
        Turn::text("done"),
        shell("ask", "ls"),
        Turn::text("done"),
        shell("again", "ls"),
        Turn::text("done"),
    ]);
    let mut editor = Editor::start(root.path(), &provider, "");
    let session = editor.open(&workspace);
    editor.prompt(3, &session);
    assert!(editor.asked.is_empty(), "{:?}", editor.asked);

    let mode = |id: &str| json!({"sessionId": session, "modeId": id});
    editor.call(4, "session/set_mode", &mode("ask"));
    editor.prompt(5, &session);
    assert_eq!(editor.asked, ["Running ls"]);

    editor.call(6, "session/set_mode", &mode("auto"));
    editor.prompt(7, &session);
    assert_eq!(editor.asked, ["Running ls"]);
}

/// The conversation the newest request carried.
fn conversation(provider: &ScriptedProvider) -> Vec<Value> {
    let requests = provider.requests();
    let body: Value =
        serde_json::from_str(&requests.last().expect("a request").body).expect("request body");
    body["messages"].as_array().expect("messages").clone()
}

/// Another name of `folder` that an editor may use: a link to it, or on Windows
/// the same name in capitals.
fn another_name(folder: &std::path::Path) -> std::path::PathBuf {
    #[cfg(unix)]
    {
        let link = folder.with_file_name("link");
        std::os::unix::fs::symlink(folder, &link).expect("link");
        link
    }
    #[cfg(windows)]
    folder.with_file_name("PROJECT")
}

/// Under any name of its folder, a session opens with the bytes it was saved with.
#[test]
fn a_reopened_session_holds_the_conversation_it_had() {
    reopens(std::path::Path::to_path_buf);
    reopens(another_name);
}

fn reopens(name: fn(&std::path::Path) -> std::path::PathBuf) {
    let root = tempfile::tempdir().expect("temporary directory");
    let workspace = root.path().join("project");
    std::fs::create_dir(&workspace).expect("workspace");
    let workspace = name(&workspace);
    std::fs::write(workspace.join("notes.txt"), "note text\n").expect("notes");
    let provider = ScriptedProvider::start(vec![
        Turn::call("read", "read_file", r#"{"path":"notes.txt"}"#),
        // A failed call is part of the conversation too.
        Turn::call("missing", "read_file", r#"{"path":"absent.txt"}"#),
        Turn::text("first answer"),
        Turn::text("second answer"),
        Turn::text("third answer"),
    ]);
    let mut editor = Editor::start(root.path(), &provider, "");
    let session = editor.open(&workspace);
    editor.prompt(3, &session);
    let before = conversation(&provider);
    drop(editor);

    let mut editor = Editor::start(root.path(), &provider, "");
    editor.load(&session, &workspace);
    editor.prompt(3, &session);
    let after = conversation(&provider);
    assert_eq!(after[..before.len()], before[..], "the saved part changed");
    let answer = &after[before.len()];
    assert_eq!(answer["role"], "assistant");
    assert!(answer["content"].to_string().contains("first answer"));
    drop(editor);

    // What the second process added is saved after what the first one wrote.
    let mut editor = Editor::start(root.path(), &provider, "");
    editor.load(&session, &workspace);
    editor.prompt(3, &session);
    let last = conversation(&provider);
    assert_eq!(last[..after.len()], after[..], "the saved part changed");
}

#[test]
fn a_session_killed_during_a_command_can_be_continued() {
    let root = tempfile::tempdir().expect("temporary directory");
    let workspace = root.path().join("project");
    std::fs::create_dir(&workspace).expect("workspace");
    std::fs::write(workspace.join("notes.txt"), "note text\n").expect("notes");
    let provider = ScriptedProvider::start(vec![
        Turn::call("read", "read_file", r#"{"path":"notes.txt"}"#),
        shell("slow", "sleep 20"),
        Turn::text("continued"),
    ]);
    let config =
        "[[permission.rules]]\ntool = \"shell\"\nmatch = \"sleep *\"\ndecision = \"allow\"\n";
    let mut editor = Editor::start(root.path(), &provider, config);
    let session = editor.open(&workspace);
    editor.prompt_until(3, &session, "Running sleep 20");
    editor.kill();

    let mut editor = Editor::start(root.path(), &provider, config);
    editor.load(&session, &workspace);
    editor.prompt(3, &session);
    let results = results(&provider);
    assert!(results[0].contains("note text"), "{results:?}");
    assert!(results[1].contains("interrupted"), "{results:?}");
}

/// The parts of the newest request that say how the model is to answer, and the
/// fields of the assistant message it sent back.
fn shape(provider: &ScriptedProvider) -> Value {
    let requests = provider.requests();
    let body: Value =
        serde_json::from_str(&requests.last().expect("a request").body).expect("request body");
    let mut shape = serde_json::Map::new();
    for (key, value) in body.as_object().expect("an object") {
        // Each host has its own instructions and tools, and the key names them.
        if !["messages", "system", "tools", "prompt_cache_key"].contains(&key.as_str()) {
            shape.insert(key.clone(), value.clone());
        }
    }
    let assistant = body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .find(|message| message["role"] == "assistant");
    let fields: Vec<&String> = assistant
        .and_then(Value::as_object)
        .map(|message| message.keys().collect())
        .unwrap_or_default();
    shape.insert("assistant fields".to_owned(), json!(fields));
    Value::Object(shape)
}

#[test]
fn an_editor_shapes_each_providers_requests_as_a_headless_run_does() {
    for (preset, model, effort) in [
        ("deepseek", "deepseek-v4.1-flash", "high"),
        ("zai", "glm-5.3", "high"),
        ("moonshot", "kimi-k3", "auto"),
        ("mistral", "devstral-3", "auto"),
        ("openrouter", "anthropic/claude-sonnet-5.6", "high"),
    ] {
        let root = tempfile::tempdir().expect("temporary directory");
        let workspace = root.path().join("project");
        std::fs::create_dir(&workspace).expect("workspace");
        let turns = || {
            let mut call = Turn::call("list", "glob_files", r#"{"pattern":"*"}"#);
            call.reasoning = Some("thinking about it".to_owned());
            ScriptedProvider::start(vec![call, Turn::text("done")])
        };
        let variables = [
            ("RUNE_PROVIDER", preset),
            ("RUNE_MODEL", model),
            ("RUNE_EFFORT", effort),
        ];

        let edited = turns();
        let mut editor = Editor::start_with(root.path(), &edited, "", &variables);
        let session = editor.open(&workspace);
        editor.prompt(3, &session);
        drop(editor);

        let headless = turns();
        let output = Command::new(env!("CARGO_BIN_EXE_rune"))
            .isolated_env()
            .env("HOME", root.path())
            .env("RUNE_HOME", root.path().join("state"))
            .env("RUNE_CONFIG", root.path().join("config.toml"))
            .env("RUNE_BASE_URL", headless.base_url())
            .env("RUNE_API_KEY_ENV", "RUNE_ACP_TEST_KEY")
            .env("RUNE_ACP_TEST_KEY", "fixture-key")
            .envs(variables)
            .current_dir(&workspace)
            .args(["ask", "go"])
            .output()
            .expect("headless run");
        assert!(output.status.success(), "{preset}: {output:?}");
        assert_eq!(shape(&edited), shape(&headless), "{preset}");
    }
}

#[test]
fn instruction_files_are_sent_to_an_editor_session_unless_turned_off() {
    for (setting, expected) in [("", true), ("context = false\n", false)] {
        let root = tempfile::tempdir().expect("temporary directory");
        let workspace = root.path().join("project");
        std::fs::create_dir(&workspace).expect("workspace");
        std::fs::write(workspace.join("AGENTS.md"), "Use tabs everywhere.\n").expect("rules");
        let provider = ScriptedProvider::start(vec![Turn::text("done")]);
        let mut editor = Editor::start(root.path(), &provider, setting);
        let session = editor.open(&workspace);
        editor.prompt(3, &session);
        let body = provider.requests().remove(0).body;
        assert_eq!(body.contains("Use tabs everywhere."), expected, "{body}");
    }
}

#[test]
fn an_editor_session_keeps_inside_the_window_ollama_loaded() {
    let server = RouteServer::start(|asked| match asked.path.as_str() {
        "/api/ps" => Reply::json(&json!({"models":[{"name":"qwen3:8b","context_length":1024}]})),
        "/api/chat" => Reply::json(&json!({"done": true})),
        _ => Reply::chat(&["done"], &json!({})),
    });
    let root = tempfile::tempdir().expect("temporary directory");
    let workspace = root.path().join("project");
    std::fs::create_dir(&workspace).expect("workspace");
    let base = format!("{}/v1", server.address());
    let unused = ScriptedProvider::start(Vec::new());
    let mut editor = Editor::start_with(
        root.path(),
        &unused,
        "",
        &[
            ("RUNE_PROVIDER", "ollama"),
            ("RUNE_BASE_URL", &base),
            ("RUNE_MODEL", "qwen3:8b"),
        ],
    );
    let session = editor.open(&workspace);
    let params = json!({"sessionId": session, "prompt": [{"type": "text", "text": "go"}]});
    editor.send(&json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt", "params": params}));
    let mut frames = String::new();
    loop {
        let frame = editor
            .frames
            .recv_timeout(TIMEOUT)
            .expect("a frame in time");
        frames.push_str(&frame.to_string());
        if frame["id"] == 3 {
            break;
        }
    }
    assert!(frames.contains("1024-token window Ollama"), "{frames}");
    assert_eq!(server.lines(), ["POST /api/chat", "GET /api/ps"]);
}

#[test]
fn an_edit_that_breaks_a_file_says_so_in_its_result() {
    let provider = ScriptedProvider::start(vec![
        Turn::call(
            "w",
            "write_file",
            r#"{"path": "a.toml", "content": "a = 1\nb = \n"}"#,
        ),
        Turn::text("Done."),
        Turn::text("Nothing to run."),
    ]);
    let root = tempfile::tempdir().expect("root");
    let work = root.path().join("work");
    std::fs::create_dir(&work).expect("workspace");
    let mut editor = Editor::start(root.path(), &provider, "");
    let session = editor.open(&work);
    editor.prompt(3, &session);
    let body = &provider.requests()[1].body;
    assert!(
        body.contains("`a.toml` has a syntax error since this edit: line 2: "),
        "{body}"
    );
}

#[test]
fn an_editor_session_stops_at_the_spending_limit() {
    // Each request costs $0.00105, so the tenth passes one cent.
    let usage = json!({"prompt_tokens": 100, "completion_tokens": 5});
    let server = RouteServer::start(move |asked| {
        let read = asked.body.matches("\"role\":\"tool\"").count();
        Reply::events(&[
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                "index":0,"id":format!("c{read}"),"type":"function",
                "function":{"name":"read_file","arguments":format!(r#"{{"path":"f{read}.txt"}}"#)}
            }]}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":usage}),
        ])
    });
    let root = tempfile::tempdir().expect("temporary directory");
    for index in 0..30 {
        std::fs::write(root.path().join(format!("f{index}.txt")), "text\n").expect("file");
    }
    let unused = ScriptedProvider::start(Vec::new());
    let mut editor = Editor::start_with(
        root.path(),
        &unused,
        "limits = { session_spend_cents = 1, max_agent_steps = 30 }\n[models.chat_completions]\n\
         id = 'fixture-model'\nprices = { input = 10000000, output = 10000000 }\n",
        &[("RUNE_BASE_URL", &format!("{}/v1", server.address()))],
    );
    let sent = || {
        let lines = server.lines();
        lines
            .iter()
            .filter(|line| line.starts_with("POST /v1/chat"))
            .count()
    };
    let session = editor.open(root.path());
    let params = json!({"sessionId": session, "prompt": [{"type": "text", "text": "go"}]});
    let answer = editor.answer_to(3, "session/prompt", &params);
    let error = answer["error"]["message"].as_str().unwrap_or_default();
    assert!(
        error.contains("this session has spent about $0.010500"),
        "{answer}"
    );
    assert_eq!(sent(), 10);
    // The next prompt is refused before anything is sent.
    let answer = editor.answer_to(4, "session/prompt", &params);
    assert!(answer.get("error").is_some(), "{answer}");
    assert_eq!(sent(), 10);
    // Another session has its own limit.
    let session = editor.open(root.path());
    let params = json!({"sessionId": session, "prompt": [{"type": "text", "text": "go"}]});
    editor.answer_to(5, "session/prompt", &params);
    assert!(sent() > 10);
}

#[test]
fn a_subagent_of_an_editor_session_counts_toward_its_limit() {
    let usage = json!({"prompt_tokens": 100, "completion_tokens": 5});
    let server = RouteServer::start(move |asked| {
        let read = asked.body.matches("\"role\":\"tool\"").count();
        let child = asked
            .body
            .contains("\"role\":\"user\",\"content\":\"CHILD TASK\"");
        let (name, arguments) = if child {
            ("read_file", format!(r#"{{"path":"f{read}.txt"}}"#))
        } else {
            (
                "subagent",
                r#"{"action":"run","task":"CHILD TASK"}"#.to_owned(),
            )
        };
        Reply::events(&[
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                "index":0,"id":format!("c{read}"),"type":"function",
                "function":{"name":name,"arguments":arguments}
            }]}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":usage}),
        ])
    });
    let root = tempfile::tempdir().expect("temporary directory");
    for index in 0..30 {
        std::fs::write(root.path().join(format!("f{index}.txt")), "text\n").expect("file");
    }
    let unused = ScriptedProvider::start(Vec::new());
    let mut editor = Editor::start_with(
        root.path(),
        &unused,
        "limits = { session_spend_cents = 1 }\n[models.chat_completions]\n\
         id = 'fixture-model'\nprices = { input = 10000000, output = 10000000 }\n",
        &[("RUNE_BASE_URL", &format!("{}/v1", server.address()))],
    );
    let session = editor.open(root.path());
    let params = json!({"sessionId": session, "prompt": [{"type": "text", "text": "go"}]});
    let answer = editor.answer_to(3, "session/prompt", &params);
    let error = answer["error"]["message"].as_str().unwrap_or_default();
    assert!(error.contains("this session has spent"), "{answer}");
    let sent = server
        .lines()
        .iter()
        .filter(|line| line.starts_with("POST /v1/chat"))
        .count();
    assert_eq!(sent, 10);
}

#[test]
fn the_sessions_of_an_editor_do_not_wait_for_each_other() {
    let root = tempfile::tempdir().expect("temporary directory");
    let on = |text: &str, turn: Turn| Turn {
        match_text: Some(text.to_owned()),
        ..turn
    };
    let provider = ScriptedProvider::start(vec![
        on("the first one", shell("held", "ls")),
        on("the first one", Turn::text("first done")),
        on("the second one", Turn::text("second done")),
    ]);
    let mut editor = Editor::start(root.path(), &provider, "permission_mode = 'ask'\n");
    let first = editor.open(root.path());
    let second = editor.open(root.path());
    editor.holds = true;
    let params = json!({"sessionId": first, "prompt": [{"type": "text", "text": "the first one"}]});
    editor.send(&json!({"jsonrpc": "2.0", "id": 10, "method": "session/prompt", "params": params}));
    // The first turn waits for the user meanwhile.
    editor.wait_until_asked();
    let state = editor.call(11, "_rune/session/state", &json!({"sessionId": first}));
    assert_eq!(state["running"], true);
    let state = editor.call(12, "_rune/session/state", &json!({"sessionId": second}));
    assert_eq!(state["running"], false);
    let ended = editor.say(13, &second, "the second one");
    assert_eq!(ended["stopReason"], "end_turn");
    assert!(editor.text("agent_message_chunk").contains("second done"));
    // A cancel reaches the session it names and no other.
    editor.call(14, "session/cancel", &json!({"sessionId": second}));
    editor.answer_held();
    let ended = editor.answer_of(10);
    assert_eq!(ended["result"]["stopReason"], "end_turn", "{ended}");
    assert!(editor.text("agent_message_chunk").contains("first done"));
}

/// An editor that is ended ends the server with a signal, and what the server
/// started would otherwise keep its port and go on writing.
#[cfg(unix)]
#[test]
fn a_command_ends_with_a_server_that_a_signal_ends() {
    let root = tempfile::tempdir().expect("temporary directory");
    let workspace = root.path().join("project");
    std::fs::create_dir(&workspace).expect("workspace");
    let provider = ScriptedProvider::start(vec![shell(
        "serve",
        "echo $$ > command.pid; exec sleep 300",
    )]);
    let mut editor = Editor::start_args(
        root.path(),
        &provider,
        "",
        &[],
        &[
            "--permission-mode",
            "full-access",
            "--allow-unsandboxed",
            "acp",
        ],
    );
    let session = editor.open(&workspace);
    editor.send(&json!({
        "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
        "params": {"sessionId": session, "prompt": [{"type": "text", "text": "serve"}]},
    }));
    let started = std::time::Instant::now();
    let pid = loop {
        let written = std::fs::read_to_string(workspace.join("command.pid")).unwrap_or_default();
        if written.ends_with('\n') {
            break written.trim().to_owned();
        }
        assert!(started.elapsed() < TIMEOUT, "the command did not start");
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let kill = |arguments: &[&str]| {
        Command::new("kill")
            .args(arguments)
            .stderr(std::process::Stdio::null())
            .status()
            .expect("kill")
            .success()
    };
    assert!(kill(&["-TERM", &editor.id().to_string()]));
    let ended = std::time::Instant::now();
    while kill(&["-0", &pid]) {
        if ended.elapsed() > TIMEOUT {
            kill(&["-KILL", &pid]);
            panic!("the command outlived the server");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

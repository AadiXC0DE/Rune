//! An editor session follows the same permission rules as the terminal, runs
//! what is approved on every host, and is whole again when it is reopened.

#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use rune_testkit::routes::{Reply, RouteServer};
use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(30);

/// A running `rune acp` that allows every permission request once.
struct Editor {
    child: Child,
    input: ChildStdin,
    frames: Receiver<Value>,
    /// The title of each tool call the client was asked about.
    asked: Vec<String>,
    /// The identifier of each of those calls, then of each call that ran.
    asked_ids: Vec<Value>,
    ran_ids: Vec<Value>,
}

impl Editor {
    fn start(root: &Path, provider: &ScriptedProvider, user_config: &str) -> Self {
        Self::start_with(root, provider, user_config, &[])
    }

    /// Starts the server with these variables added to the fixture's own.
    fn start_with(
        root: &Path,
        provider: &ScriptedProvider,
        user_config: &str,
        variables: &[(&str, &str)],
    ) -> Self {
        let config = root.join("config.toml");
        std::fs::write(&config, user_config).expect("user configuration");
        let mut command = Command::new(env!("CARGO_BIN_EXE_rune"));
        command.isolated_env().with_external_programs();
        // Windows has no command sandbox, so its default is what is tested
        // there. Elsewhere a host without one must not decide this test.
        #[cfg(not(windows))]
        command.env("RUNE_ALLOW_UNSANDBOXED", "1");
        let mut child = command
            .env("HOME", root)
            .env("RUNE_HOME", root.join("state"))
            .env("RUNE_CONFIG", &config)
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("RUNE_PROVIDER", "chat_completions")
            .env("RUNE_BASE_URL", provider.base_url())
            .env("RUNE_MODEL", "fixture-model")
            .env("RUNE_API_KEY_ENV", "RUNE_ACP_TEST_KEY")
            .env("RUNE_ACP_TEST_KEY", "fixture-key")
            .envs(variables.iter().copied())
            .current_dir(root)
            .arg("acp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("editor server");
        let input = child.stdin.take().expect("stdin");
        let output = child.stdout.take().expect("stdout");
        let (sender, frames) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                let frame = serde_json::from_str(&line).expect("protocol frame");
                if sender.send(frame).is_err() {
                    break;
                }
            }
        });
        let mut editor = Self {
            child,
            input,
            frames,
            asked: Vec::new(),
            asked_ids: Vec::new(),
            ran_ids: Vec::new(),
        };
        editor.call(1, "initialize", &json!({"protocolVersion": 1}));
        editor
    }

    fn send(&mut self, frame: &Value) {
        writeln!(self.input, "{frame}").expect("write frame");
        self.input.flush().expect("flush frame");
    }

    fn call(&mut self, id: u64, method: &str, params: &Value) -> Value {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let frame = self.frames.recv_timeout(TIMEOUT).expect("a frame in time");
            let update = &frame["params"]["update"];
            if update["sessionUpdate"] == "tool_call" {
                self.ran_ids.push(update["toolCallId"].clone());
            }
            if frame["method"] == "session/request_permission" {
                self.asked_ids
                    .push(frame["params"]["toolCall"]["toolCallId"].clone());
                let title = &frame["params"]["toolCall"]["title"];
                self.asked.push(title.as_str().expect("title").to_owned());
                self.send(&json!({
                    "jsonrpc": "2.0",
                    "id": frame["id"],
                    "result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}},
                }));
            } else if frame["id"] == id {
                assert!(frame.get("error").is_none(), "{frame}");
                return frame["result"].clone();
            }
        }
    }

    fn open(&mut self, workspace: &Path) -> Value {
        let params = json!({"cwd": workspace, "mcpServers": []});
        self.call(2, "session/new", &params)["sessionId"].clone()
    }

    /// Reopens a stored session, as an editor does after it was closed.
    fn load(&mut self, session: &Value, workspace: &Path) {
        let params = json!({"sessionId": session, "cwd": workspace, "mcpServers": []});
        self.call(2, "session/load", &params);
    }

    /// Sends a prompt and returns once the tool call of this title is running.
    fn prompt_until(&mut self, id: u64, session: &Value, title: &str) {
        let params = json!({"sessionId": session, "prompt": [{"type": "text", "text": "go"}]});
        self.send(
            &json!({"jsonrpc": "2.0", "id": id, "method": "session/prompt", "params": params}),
        );
        loop {
            let frame = self.frames.recv_timeout(TIMEOUT).expect("a frame in time");
            let update = &frame["params"]["update"];
            if update["sessionUpdate"] == "tool_call" && update["title"] == title {
                return;
            }
        }
    }

    fn prompt(&mut self, id: u64, session: &Value) {
        let params = json!({"sessionId": session, "prompt": [{"type": "text", "text": "go"}]});
        self.call(id, "session/prompt", &params);
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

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
        shell("asked", "mkdir made"),
        Turn::text("done"),
    ]);
    let mut editor = Editor::start(
        root.path(),
        &provider,
        "[[permission.rules]]\ntool = \"shell\"\nmatch = \"mkdir refused\"\ndecision = \"deny\"\n",
    );
    let session = editor.open(&workspace);
    editor.prompt(3, &session);

    let results = results(&provider);
    assert_eq!(editor.asked, ["Running mkdir made"], "{results:?}");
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
    assert!(workspace.join("made").is_dir(), "{results:?}");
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

#[test]
fn a_reopened_session_holds_the_conversation_it_had() {
    let root = tempfile::tempdir().expect("temporary directory");
    let workspace = root.path().join("project");
    std::fs::create_dir(&workspace).expect("workspace");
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
    drop(editor);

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

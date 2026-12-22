//! An editor session follows the same permission rules as the terminal, and an
//! approved command runs on every host.

#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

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
}

impl Editor {
    fn start(root: &Path, provider: &ScriptedProvider, user_config: &str) -> Self {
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
            if frame["method"] == "session/request_permission" {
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

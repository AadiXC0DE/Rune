//! A client of `rune acp`, as an editor is one.

#![allow(dead_code, clippy::expect_used, clippy::panic)]

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use rune_testkit::scripted::ScriptedProvider;
use serde_json::{Value, json};

use crate::support::CommandExt as _;

pub const TIMEOUT: Duration = Duration::from_secs(30);

/// A running `rune acp` that allows every permission request once.
pub struct Editor {
    child: Child,
    /// Taken when the client leaves.
    input: Option<ChildStdin>,
    pub frames: Receiver<Value>,
    /// Every update the client was sent, oldest first.
    pub updates: Vec<Value>,
    /// The title of each tool call the client was asked about.
    pub asked: Vec<String>,
    /// What each of those requests carried.
    pub permissions: Vec<Value>,
    /// The identifier of each of those calls, then of each call that ran.
    pub asked_ids: Vec<Value>,
    pub ran_ids: Vec<Value>,
    /// How it answers when asked for permission.
    pub answer: &'static str,
    /// Whether it leaves such requests open for now, and those it left.
    pub holds: bool,
    held: Vec<Value>,
    /// What the server said of itself.
    pub welcome: Value,
    /// Everything else the server asked and has no answer to yet.
    questions: Vec<Value>,
    /// Answers nobody has asked for yet.
    answers: Vec<Value>,
}

impl Editor {
    pub fn start(root: &Path, provider: &ScriptedProvider, user_config: &str) -> Self {
        Self::start_with(root, provider, user_config, &[])
    }

    /// Starts the server with these variables added to the fixture's own.
    pub fn start_with(
        root: &Path,
        provider: &ScriptedProvider,
        user_config: &str,
        variables: &[(&str, &str)],
    ) -> Self {
        Self::start_args(root, provider, user_config, variables, &["acp"])
    }

    /// Starts the server with these arguments.
    pub fn start_args(
        root: &Path,
        provider: &ScriptedProvider,
        user_config: &str,
        variables: &[(&str, &str)],
        args: &[&str],
    ) -> Self {
        let config = root.join("config.toml");
        std::fs::write(&config, user_config).expect("user configuration");
        let mut command = rune(root, &provider.base_url());
        command
            .envs(variables.iter().copied())
            .current_dir(root)
            .args(args);
        Self::over(command)
    }

    /// Starts the server with this command.
    pub fn over(command: Command) -> Self {
        Self::introduced(command, &json!({"protocolVersion": 1}))
    }

    /// Starts the server as the client that says this of itself.
    pub fn introduced(mut command: Command, handshake: &Value) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("editor server");
        let input = Some(child.stdin.take().expect("stdin"));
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
            updates: Vec::new(),
            asked: Vec::new(),
            permissions: Vec::new(),
            asked_ids: Vec::new(),
            ran_ids: Vec::new(),
            answer: "allow_once",
            holds: false,
            held: Vec::new(),
            welcome: Value::Null,
            questions: Vec::new(),
            answers: Vec::new(),
        };
        editor.welcome = editor.call(1, "initialize", handshake);
        editor
    }

    pub fn send(&mut self, frame: &Value) {
        let input = self.input.as_mut().expect("the client is there");
        writeln!(input, "{frame}").expect("write frame");
        input.flush().expect("flush frame");
    }

    pub fn call(&mut self, id: u64, method: &str, params: &Value) -> Value {
        let frame = self.answer_to(id, method, params);
        assert!(frame.get("error").is_none(), "{frame}");
        frame["result"].clone()
    }

    /// Calls a method and returns the whole answer, an error included.
    pub fn answer_to(&mut self, id: u64, method: &str, params: &Value) -> Value {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        self.answer_of(id)
    }

    /// Waits for the answer to a request that was sent.
    pub fn answer_of(&mut self, id: u64) -> Value {
        loop {
            if let Some(at) = self.answers.iter().position(|frame| frame["id"] == id) {
                return self.answers.remove(at);
            }
            self.take_frame();
        }
    }

    /// Waits until a permission request is held.
    pub fn wait_until_asked(&mut self) {
        while self.held.is_empty() {
            self.take_frame();
        }
    }

    /// Answers what was held, and from now on at once.
    pub fn answer_held(&mut self) {
        self.holds = false;
        for id in std::mem::take(&mut self.held) {
            self.answer_permission(&id);
        }
    }

    fn answer_permission(&mut self, id: &Value) {
        let outcome = if self.answer == "cancelled" {
            json!({"outcome": "cancelled"})
        } else {
            json!({"outcome": "selected", "optionId": self.answer})
        };
        self.send(&json!({"jsonrpc": "2.0", "id": id, "result": {"outcome": outcome}}));
    }

    /// Tells the server something that has no answer.
    pub fn notify(&mut self, method: &str, params: &Value) {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// Waits until the server asks something else than a permission, and answers
    /// that with `result`.
    pub fn answer_question(&mut self, result: &Value) -> Value {
        while self.questions.is_empty() {
            self.take_frame();
        }
        let asked = self.questions.remove(0);
        self.send(&json!({"jsonrpc": "2.0", "id": asked["id"], "result": result}));
        asked
    }

    /// Reads one frame and keeps what it says.
    fn take_frame(&mut self) {
        let frame = self.frames.recv_timeout(TIMEOUT).expect("a frame in time");
        let update = &frame["params"]["update"];
        if update.is_object() {
            self.updates.push(update.clone());
        }
        if update["sessionUpdate"] == "tool_call" && update["status"] == "in_progress" {
            self.ran_ids.push(update["toolCallId"].clone());
        }
        if frame["method"] == "session/request_permission" {
            self.permissions.push(frame["params"].clone());
            self.asked_ids
                .push(frame["params"]["toolCall"]["toolCallId"].clone());
            let title = &frame["params"]["toolCall"]["title"];
            self.asked.push(title.as_str().expect("title").to_owned());
            if self.holds {
                self.held.push(frame["id"].clone());
            } else {
                self.answer_permission(&frame["id"]);
            }
        } else if frame.get("method").is_none() {
            self.answers.push(frame);
        } else if frame.get("id").is_some() {
            self.questions.push(frame);
        }
    }

    pub fn open(&mut self, workspace: &Path) -> Value {
        let params = json!({"cwd": workspace, "mcpServers": []});
        self.call(2, "session/new", &params)["sessionId"].clone()
    }

    /// Reopens a stored session, as an editor does after it was closed.
    pub fn load(&mut self, session: &Value, workspace: &Path) {
        let params = json!({"sessionId": session, "cwd": workspace, "mcpServers": []});
        self.call(2, "session/load", &params);
    }

    /// Sends a prompt and returns once the tool call of this title is running.
    pub fn prompt_until(&mut self, id: u64, session: &Value, title: &str) {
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

    pub fn prompt(&mut self, id: u64, session: &Value) {
        self.say(id, session, "go");
    }

    /// Sends a prompt and returns the result once its turn has ended.
    pub fn say(&mut self, id: u64, session: &Value, text: &str) -> Value {
        let params = json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]});
        self.call(id, "session/prompt", &params)
    }

    /// The text of every update of this kind so far, joined.
    pub fn text(&self, kind: &str) -> String {
        self.updates
            .iter()
            .filter(|update| update["sessionUpdate"] == kind)
            .filter_map(|update| update["content"]["text"].as_str())
            .collect()
    }

    /// Ends the server at once, whatever it is doing.
    /// The process id of the server.
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Waits for the server to end by itself.
    pub fn wait(&mut self) -> std::process::ExitStatus {
        self.child.wait().expect("the server ends")
    }

    pub fn kill(mut self) {
        self.child.kill().expect("the server is killed");
        self.child.wait().expect("the server ended");
    }
}

impl Drop for Editor {
    /// Leaves as an editor does, by closing the connection. A server that is
    /// killed while it starts a program on Windows can leave that program behind,
    /// suspended for ever and holding on to the output of the test run.
    fn drop(&mut self) {
        drop(self.input.take());
        let started = std::time::Instant::now();
        while started.elapsed() < Duration::from_secs(10) {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `rune` with the profile an editor's server under `root` has.
pub fn rune(root: &Path, base_url: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rune"));
    command.isolated_env().with_external_programs();
    // Windows has no command sandbox, so its default is what is tested
    // there. Elsewhere a host without one must not decide this test.
    #[cfg(not(windows))]
    command.env("RUNE_ALLOW_UNSANDBOXED", "1");
    command
        .env("HOME", root)
        .env("RUNE_HOME", root.join("state"))
        .env("RUNE_CONFIG", root.join("config.toml"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("RUNE_PROVIDER", "chat_completions")
        .env("RUNE_BASE_URL", base_url)
        .env("RUNE_MODEL", "fixture-model")
        .env("RUNE_API_KEY_ENV", "RUNE_ACP_TEST_KEY")
        .env("RUNE_ACP_TEST_KEY", "fixture-key")
        .current_dir(root);
    command
}

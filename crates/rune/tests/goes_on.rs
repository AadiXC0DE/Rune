//! A saved session goes on with the model, the effort and the permission mode it
//! was left on, whichever way it is opened again.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

#[path = "support/editor.rs"]
mod editor;
mod support;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use editor::Editor;
use rune_testkit::routes::{Reply, RouteServer};
use serde_json::{Value, json};
use support::CommandExt as _;

/// A model that writes `made.txt` with a command when it is told to make it. The
/// server lists two.
fn server() -> RouteServer {
    RouteServer::start(|asked| {
        if asked.path.contains("/models") {
            return Reply::json(&json!({"data": [{"id": "m"}, {"id": "m-small"}]}));
        }
        let messages = asked.json()["messages"].clone();
        let last = messages.as_array().and_then(|all| all.last()).cloned();
        let last = last.unwrap_or_default();
        let told = last["content"].as_str().unwrap_or_default();
        // The reviewer reads the same words, and has no tools.
        if last["role"] == "user" && told.contains("make it") && !asked.json()["tools"].is_null() {
            // One nobody has to look at where a sandbox holds it, as macOS always does,
            // unless a program of its own writes the file.
            let write = if cfg!(target_os = "macos") {
                r#"awk 'BEGIN { print "x" > "made.txt" }'"#
            } else {
                "echo x > made.txt"
            };
            let write = json!({"action": "run", "command": write});
            return Reply::events(&[
                json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                    "index":0,"id":format!("call-{}", asked.body.len()),"type":"function",
                    "function":{"name":"shell","arguments":write.to_string()}
                }]}}]}),
                json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
            ]);
        }
        Reply::chat(&["Said."], &json!({}))
    })
}

struct Home {
    root: tempfile::TempDir,
    server: RouteServer,
}

impl Home {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("home");
        std::fs::create_dir_all(root.path().join("work")).expect("project");
        let config = root.path().join("config/rune");
        std::fs::create_dir_all(&config).expect("config");
        // New sessions start on `m`, at no effort in particular, in `auto`.
        std::fs::write(
            config.join("config.toml"),
            "auto_upgrade = false\n[models]\nchat_completions = \"m\"\n",
        )
        .expect("settings");
        Self {
            root,
            server: server(),
        }
    }

    fn made(&self) -> PathBuf {
        self.root.path().join("work/made.txt")
    }

    fn command(&self, arguments: &[&str]) -> Command {
        let root = self.root.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_rune"));
        command
            .isolated_env()
            .env("HOME", root)
            .env("RUNE_HOME", root.join("state"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("RUNE_PROVIDER", "chat_completions")
            .env("RUNE_BASE_URL", self.server.address())
            .env("OPENAI_API_KEY", "fixture-key")
            .env("RUNE_ALLOW_UNSANDBOXED", "1")
            .current_dir(root.join("work"))
            .args(arguments);
        command
    }

    fn run(&self, arguments: &[&str]) -> Output {
        let output = self.command(arguments).stdin(Stdio::null()).output();
        output.expect("CLI")
    }

    /// A session of plain lines, and what it printed.
    fn session(&self, arguments: &[&str], lines: &[&str]) -> String {
        let mut child = self
            .command(&[&["--accessible"], arguments].concat())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("CLI");
        let mut input = child.stdin.take().expect("stdin");
        writeln!(input, "{}\n/quit", lines.join("\n")).expect("lines");
        drop(input);
        let output = child.wait_with_output().expect("output");
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(output.status.success(), "{stdout}\n{output:?}");
        stdout
    }

    /// The model and the effort of the last answer, but for the reviewer's.
    fn sent(&self) -> (String, String) {
        let asked = self.server.asked();
        let answers = asked.iter().rev().filter(|it| it.path.contains("/chat"));
        let last = answers
            .map(rune_testkit::routes::Asked::json)
            .find(|body| !body["tools"].is_null())
            .expect("a request");
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        (text(&last["model"]), text(&last["reasoning_effort"]))
    }

    /// How often the safety reviewer was asked, which has no tools.
    fn reviewed(&self) -> usize {
        let asked = self.server.asked();
        let answers = asked.iter().filter(|it| it.path.contains("/chat"));
        answers.filter(|it| it.json()["tools"].is_null()).count()
    }

    fn id(&self) -> String {
        let log = self.log();
        let id = log.parent().and_then(Path::file_name).expect("id");
        id.to_str().expect("text").to_owned()
    }

    /// The log of the only session.
    fn log(&self) -> PathBuf {
        let sessions = self.root.path().join("state/sessions");
        let mut found = std::fs::read_dir(sessions).expect("sessions");
        let only = found.next().expect("a session").expect("entry");
        only.path().join("events.jsonl")
    }
}

fn on(model: &str, effort: &str) -> (String, String) {
    (model.to_owned(), effort.to_owned())
}

#[test]
fn a_terminal_session_goes_on_as_it_was_left() {
    let home = Home::new();
    let lines = ["/model m-small", "/effort high", "/plan", "one"];
    home.session(&[], &lines);
    assert_eq!(home.sent(), on("m-small", "high"));

    let shown = home.session(&["-c"], &["make it"]);
    let line = "this session goes on with m-small, effort high, plan mode";
    assert_eq!(shown.matches(line).count(), 1, "{shown}");
    assert_eq!(home.sent(), on("m-small", "high"));
    assert!(!home.made().exists(), "{shown}");
    assert!(shown.contains("plan mode"), "{shown}");

    // Another way to open it, and still it only reads.
    let output = home.run(&["ask", "--continue", "make it"]);
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(said.contains(&format!("rune: {line}\n")), "{said}");
    assert_eq!(home.sent(), on("m-small", "high"));
    assert!(!home.made().exists(), "{said}");

    // A flag comes first, and is what the session goes on with then.
    let flags = ["--model", "m", "--permission-mode", "full-access"];
    home.run(&[&flags[..], &["ask", "--continue", "make it"]].concat());
    assert_eq!(home.sent(), on("m", "high"));
    assert!(home.made().exists());

    // Full access is given again or not had.
    std::fs::remove_file(home.made()).expect("remove");
    let shown = home.session(&["-c"], &["/permissions"]);
    assert!(
        shown.contains(
            "goes on with m, effort high, auto; it had full access, which has to be given again"
        ),
        "{shown}"
    );
    assert!(shown.contains("permission mode: auto"), "{shown}");
}

#[test]
fn a_run_goes_on_in_the_stricter_mode_it_began_in() {
    let home = Home::new();
    home.run(&["--permission-mode", "ask", "ask", "one"]);
    let output = home.run(&["ask", "--continue", "make it"]);
    assert!(!home.made().exists(), "{output:?}");
    // In `auto` the reviewer would have been asked.
    assert_eq!(home.reviewed(), 0, "{output:?}");
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(said.contains("goes on with m, ask\n"), "{said}");
    home.run(&["--permission-mode", "auto", "ask", "--continue", "make it"]);
    assert!(home.reviewed() > 0);

    // Another session has nothing of that.
    let output = home.run(&["ask", "one"]);
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!said.contains("goes on"), "{said}");
    // Nor has one that is on what the settings say anything to say.
    let output = home.run(&["ask", "--continue", "two"]);
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!said.contains("goes on"), "{said}");
}

#[test]
fn a_session_of_an_earlier_version_goes_on_with_the_settings() {
    let home = Home::new();
    home.run(&[
        "--model",
        "m-small",
        "--permission-mode",
        "ask",
        "ask",
        "one",
    ]);
    // It recorded nothing of the kind, and its summary did not either.
    let log = home.log();
    let text = std::fs::read_to_string(&log).expect("log");
    let line = text
        .lines()
        .find(|line| line.contains("model_set"))
        .expect("what it was on");
    let mut frame: Value = serde_json::from_str(line).expect("frame");
    frame["event"] = json!({"kind": "title_set", "title": "one"});
    std::fs::write(&log, text.replace(line, &frame.to_string())).expect("log");
    std::fs::remove_file(log.with_file_name("session.json")).expect("summary");

    let output = home.run(&["ask", "--continue", "make it"]);
    assert_eq!(home.sent().0, "m", "{output:?}");
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!said.contains("goes on"), "{said}");
}

#[test]
fn a_model_that_is_not_offered_any_more_is_named() {
    let home = Home::new();
    home.session(&[], &["/model m-old", "one"]);
    let shown = home.session(&["-c"], &["two"]);
    assert!(
        shown.contains("chat_completions does not list m-old any more; choose another with /model"),
        "{shown}"
    );
    let output = home.run(&["ask", "--continue", "three"]);
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(said.contains("does not list m-old any more"), "{said}");
    assert_eq!(home.sent().0, "m-old");
}

#[test]
fn going_over_to_a_session_takes_up_what_it_was_left_on() {
    let home = Home::new();
    let first = home.session(
        &[],
        &["/model m-small", "/effort low", "/permissions ask", "one"],
    );
    let (_, id) = first.split_once("Notice: session ").expect(&first);
    let id = id.split_whitespace().next().expect("an id");
    let resume = format!("/resume {id}");
    let shown = home.session(&[], &["two", &resume, "/permissions", "three"]);
    assert!(
        shown.contains("resumed \"one\" with m-small, effort low, ask"),
        "{shown}"
    );
    assert!(shown.contains("permission mode: ask"), "{shown}");
    assert_eq!(home.sent(), on("m-small", "low"));
}

/// The settings are what counts for a session nobody chose a mode for, and a flag of
/// this run is not loosened by one that was.
#[test]
fn a_mode_nobody_chose_is_that_of_the_settings() {
    let home = Home::new();
    home.run(&["ask", "one"]);
    let settings = home.root.path().join("config/rune/config.toml");
    let text = std::fs::read_to_string(&settings).expect("settings");
    let stricter = format!("permission_mode = \"ask\"\n{text}");
    std::fs::write(&settings, &stricter).expect("settings");
    let output = home.run(&["ask", "--continue", "make it"]);
    assert!(!home.made().exists(), "{output:?}");
    assert_eq!(home.reviewed(), 0, "{output:?}");

    // Chosen in it, it holds, but not against a flag.
    home.session(&["-c"], &["/permissions auto", "two"]);
    let id = home.id();
    let mode = |flags: &[&str]| {
        let (editor, opened) = loaded_with(&home, &id, flags);
        editor.kill();
        opened["modes"]["currentModeId"].clone()
    };
    assert_eq!(mode(&[]), "auto");
    assert_eq!(mode(&["--permission-mode", "ask"]), "ask");
}

/// Rune is killed with the window it is in.
#[test]
fn a_stricter_mode_is_kept_before_the_next_message() {
    let home = Home::new();
    let mut child = home
        .command(&["--accessible"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("CLI");
    let mut input = child.stdin.take().expect("stdin");
    writeln!(input, "one\n/permissions ask\n/plan").expect("lines");
    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let kept = || {
        let sessions = home.root.path().join("state/sessions");
        let found = std::fs::read_dir(sessions)
            .ok()
            .and_then(|mut all| all.next());
        let log = found.and_then(|entry| {
            std::fs::read_to_string(entry.ok()?.path().join("events.jsonl")).ok()
        });
        log.is_some_and(|log| log.contains("\"mode\":\"ask\",\"planning\":true"))
    };
    while !kept() {
        assert!(std::time::Instant::now() < until, "not kept");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    child.kill().expect("kill");
    child.wait().expect("ended");
}

/// Opens the session in an editor.
fn loaded(home: &Home, id: &str) -> (Editor, Value) {
    loaded_with(home, id, &[])
}

fn loaded_with(home: &Home, id: &str, flags: &[&str]) -> (Editor, Value) {
    let mut command = home.command(&[flags, &["acp"]].concat());
    command.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut editor = Editor::over(command);
    let folder: &Path = &home.root.path().join("work");
    let opened = editor.call(
        2,
        "session/load",
        &json!({"sessionId": id, "cwd": folder, "mcpServers": []}),
    );
    (editor, opened)
}

#[test]
fn an_editor_goes_on_with_the_mode_too() {
    let home = Home::new();
    home.session(&[], &["/model m-small", "/permissions ask", "/plan", "one"]);
    let log = home.log();
    let id = log.parent().and_then(Path::file_name).expect("id");
    let id = id.to_str().expect("text").to_owned();
    let (mut editor, opened) = loaded(&home, &id);
    assert_eq!(opened["modes"]["currentModeId"], "plan", "{opened}");
    // Leaving plan mode in the editor holds the next time as well.
    let mode = json!({"sessionId": id, "modeId": "auto"});
    editor.call(3, "session/set_mode", &mode);
    // What there is to say comes after the answer, and before the next answer about
    // this session. One about something else may come first.
    let told = editor.text("agent_message_chunk");
    let line = "goes on with m-small, plan mode";
    assert!(told.contains(line), "{told}");
    editor.kill();
    let shown = home.session(&["-c"], &["two"]);
    assert!(shown.contains("goes on with m-small, auto"), "{shown}");
    assert_eq!(home.sent().0, "m-small");
}

/// A client that still shows the conversation takes the session up without having it
/// replayed, and one that copies a session gets a new one. Both are told the same.
#[test]
fn a_session_taken_up_or_copied_says_what_a_loaded_one_does() {
    let home = Home::new();
    let folder = home.root.path().join("work");
    std::fs::create_dir_all(folder.join(".rune/commands")).expect("commands");
    std::fs::write(folder.join(".rune/commands/look.md"), "Look at it.").expect("command");
    let mut command = home.command(&["acp"]);
    command.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut editor = Editor::over(command);
    let session = editor.open(&folder);
    let named = json!({"sessionId": session, "cwd": folder, "mcpServers": []});
    let mode = json!({"sessionId": session, "modeId": "full_access"});
    editor.call(3, "session/set_mode", &mode);
    editor.prompt(4, &session);
    let opened = |editor: &mut Editor, id: u64, method: &str| {
        editor.updates.clear();
        editor.call(id, method, &named);
        // What there is to say comes after the answer, and before the next.
        editor.call(id + 1, "_rune/session/state", &named);
        let told = json!(editor.updates).to_string();
        assert!(
            told.contains("available_commands_update"),
            "{method}: {told}"
        );
        assert!(told.contains("\"look\""), "{method}: {told}");
        assert!(
            told.contains("full access, which has to be given again"),
            "{method}: {told}"
        );
    };
    opened(&mut editor, 10, "_rune/session/fork");
    for (id, method) in [(20, "session/load"), (30, "session/resume")] {
        editor.call(id + 5, "session/close", &named);
        opened(&mut editor, id, method);
    }
}

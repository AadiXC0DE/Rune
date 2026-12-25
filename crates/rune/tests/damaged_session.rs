//! A session with a line in its log that cannot be read, through the real binary.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

#[path = "support/editor.rs"]
mod editor;
mod support;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use editor::Editor;
use rune_testkit::routes::{Reply, RouteServer};
use serde_json::json;
use support::CommandExt as _;

struct Home {
    root: tempfile::TempDir,
    server: RouteServer,
}

impl Home {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("home");
        std::fs::create_dir_all(root.path().join("work")).expect("project");
        Self {
            root,
            server: RouteServer::start(|_| Reply::chat(&["Said."], &json!({}))),
        }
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
            .env("RUNE_MODEL", "fixture-model")
            .env("OPENAI_API_KEY", "fixture-key")
            .current_dir(root.join("work"))
            .args(arguments);
        command
    }

    fn run(&self, arguments: &[&str]) -> Output {
        let output = self.command(arguments).stdin(Stdio::null()).output();
        output.expect("CLI")
    }

    /// The logs of the sessions there are.
    fn logs(&self) -> Vec<PathBuf> {
        let sessions = self.root.path().join("state/sessions");
        let found = std::fs::read_dir(sessions).expect("sessions");
        let logs = found.map(|entry| entry.expect("entry").path().join("events.jsonl"));
        logs.filter(|log| log.exists()).collect()
    }
}

/// What a command printed, wherever.
fn said(output: &Output) -> String {
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    [text(&output.stdout), text(&output.stderr)].concat()
}

#[test]
fn a_damaged_session_is_listed_with_what_helps_and_goes_on_afterwards() {
    let home = Home::new();
    for words in ["FIRST words", "SECOND words", "THIRD words"] {
        let more: &[&str] = if words.starts_with("FIRST") {
            &["ask", words]
        } else {
            &["ask", "--continue", words]
        };
        let output = home.run(more);
        assert!(output.status.success(), "{output:?}");
    }
    let log = home.logs().remove(0);
    let id = log.parent().and_then(Path::file_name).expect("id");
    let id = id.to_str().expect("text").to_owned();
    // The line with the second message.
    let text = std::fs::read(&log).expect("log");
    let mut lines: Vec<&[u8]> = text.split_inclusive(|byte| *byte == b'\n').collect();
    let holds = |line: &&[u8]| line.windows(6).any(|part| part == b"SECOND");
    let at = lines.iter().position(holds).expect("the second message");
    lines[at] = b"\xff\xfe{broken\n";
    std::fs::write(&log, lines.concat()).expect("damage");

    let recover = format!("rune session recover {id}");
    for arguments in [
        &["sessions"][..],
        &["sessions", "--all"],
        &["ask", "--continue", "go on"],
        &["ask", "--resume", &id, "go on"],
        &["session", &id],
    ] {
        let output = home.run(arguments);
        let said = said(&output);
        assert!(said.contains(&recover), "{arguments:?}: {said}");
        let lists = arguments[0] == "sessions";
        assert_eq!(output.status.success(), lists, "{arguments:?}: {said}");
        assert!(!lists || said.contains("damaged") && said.contains("FIRST words"));
    }
    let mut command = home.command(&["acp"]);
    command.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut editor = Editor::over(command);
    let listed = editor.call(2, "session/list", &json!({}));
    let title = listed["sessions"][0]["title"].as_str().unwrap_or_default();
    assert!(title.ends_with("(damaged)"), "{listed}");
    editor.kill();

    let output = home.run(&["session", "recover", &id]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(home.logs().len(), 2);
    let output = home.run(&["ask", "--continue", "FOURTH words"]);
    assert!(output.status.success(), "{output:?}");
    let asked = home.server.asked();
    let sent = &asked.last().expect("a request").body;
    for words in ["FIRST words", "THIRD words", "FOURTH words"] {
        assert!(sent.contains(words), "{words} in {sent}");
    }
    assert!(!sent.contains("SECOND words"), "{sent}");

    // The damaged one is there until it is removed.
    let output = home.run(&["session", "delete", &id]);
    assert!(output.status.success(), "{output:?}");
    assert!(!said(&home.run(&["sessions"])).contains("damaged"));
}

/// The first line names the folder, and another may have said that the session is in
/// `ask` or what a turn did to the files.
#[test]
fn what_a_lost_line_may_have_said_is_taken_at_its_strictest() {
    let home = Home::new();
    let output = home.run(&["--permission-mode", "auto", "ask", "FIRST words"]);
    assert!(output.status.success(), "{output:?}");
    let log = home.logs().remove(0);
    let id = log.parent().and_then(Path::file_name).expect("id");
    let id = id.to_str().expect("text").to_owned();
    let text = std::fs::read(&log).expect("log");
    let mut lines: Vec<&[u8]> = text.split_inclusive(|byte| *byte == b'\n').collect();
    lines[0] = b"{broken\n";
    std::fs::write(&log, lines.concat()).expect("damage");
    let _ = std::fs::remove_file(log.with_file_name("session.json"));

    let listed = said(&home.run(&["sessions"]));
    assert!(
        listed.contains(&id) && listed.contains("damaged"),
        "{listed}"
    );
    let output = home.run(&["session", "recover", &id]);
    assert!(output.status.success(), "{output:?}");
    let told = said(&output);
    assert!(told.contains("its folder was lost"), "{told}");
    assert!(told.contains("goes on in the mode `ask`"), "{told}");
    let saved = home.logs().into_iter().find(|other| *other != log);
    let saved = std::fs::read_to_string(saved.expect("recovered")).expect("log");
    assert!(!saved.contains("workspace_checkpoint"), "{saved}");
    let mode = saved.lines().rev().find(|line| line.contains("model_set"));
    assert!(
        mode.is_some_and(|line| line.contains("\"mode\":\"ask\"")),
        "{saved}"
    );
    // It is the one to go on with here.
    let output = home.run(&["ask", "--continue", "SECOND words"]);
    assert!(output.status.success(), "{output:?}");
    let asked = home.server.asked();
    let sent = &asked.last().expect("a request").body;
    assert!(sent.contains("FIRST words"), "{sent}");
}

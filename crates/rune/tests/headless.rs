//! What a script or a CI job relies on, through the real binary.

#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use rune_session::SessionEvent;
use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::Value;

/// A home and a workspace of its own, and a provider with a script.
struct Fixture {
    temp: tempfile::TempDir,
    provider: ScriptedProvider,
}

impl Fixture {
    fn new(turns: Vec<Turn>) -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(temp.path().join("workspace")).expect("workspace");
        Self {
            temp,
            provider: ScriptedProvider::start(turns),
        }
    }

    fn root(&self) -> &Path {
        self.temp.path()
    }

    fn workspace(&self) -> PathBuf {
        std::fs::canonicalize(self.root().join("workspace")).expect("canonical workspace")
    }

    /// Writes a file of the workspace, with the directories above it.
    fn write(&self, path: &str, text: &str) {
        let path = self.workspace().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        std::fs::write(path, text).expect("write");
    }

    fn command(&self, arguments: &[&str]) -> Command {
        let root = self.root();
        let mut command = Command::new(env!("CARGO_BIN_EXE_rune"));
        command
            .isolated_env()
            .with_external_programs()
            .env("HOME", root.join("home"))
            .env("RUNE_HOME", root.join("state"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_STATE_HOME", root.join("xdg-state"))
            .env("RUNE_PROVIDER", "chat_completions")
            .env("RUNE_BASE_URL", self.provider.base_url())
            .env("RUNE_MODEL", "scripted")
            .env("RUNE_API_KEY_ENV", "RUNE_SCENARIO_KEY")
            .env("RUNE_SCENARIO_KEY", "scenario-key")
            .args(["--permission-mode", "full-access", "--allow-unsandboxed"])
            .args(arguments)
            .current_dir(self.workspace());
        command
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.command(arguments).output().expect("the binary to run")
    }

    /// Runs and returns the JSON result, whatever the exit code.
    fn json(&self, arguments: &[&str]) -> Value {
        let output = self.run(arguments);
        serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{output:?}"))
    }

    /// The body of each request so far.
    fn sent(&self) -> Vec<Value> {
        self.provider
            .requests()
            .iter()
            .map(|request| serde_json::from_str(&request.body).expect("request JSON"))
            .collect()
    }

    fn sessions(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.root().join("state").join("sessions"))
            .map(|entries| {
                entries
                    .flatten()
                    .filter_map(|entry| entry.file_name().into_string().ok())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    fn session_dir(&self, id: &str) -> camino::Utf8PathBuf {
        let dir = self.root().join("state").join("sessions").join(id);
        camino::Utf8PathBuf::from_path_buf(dir).expect("utf8")
    }

    fn events(&self, id: &str) -> Vec<SessionEvent> {
        rune_session::load_read_only(&self.session_dir(id))
            .expect("saved session")
            .events
            .into_iter()
            .map(|frame| frame.event)
            .collect()
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn messages(request: &Value) -> &Vec<Value> {
    request["messages"].as_array().expect("messages")
}

/// The later request must open with everything the earlier one sent.
fn assert_goes_on(earlier: &Value, later: &Value) {
    assert_eq!(earlier["tools"], later["tools"]);
    let (earlier, later) = (messages(earlier), messages(later));
    assert!(later.len() > earlier.len());
    assert_eq!(earlier[..], later[..earlier.len()]);
}

#[test]
fn a_saved_session_goes_on_headless_with_the_bytes_it_was_sent() {
    let fixture = Fixture::new(vec![
        Turn::call("call_1", "read_file", r#"{"path":"notes.txt"}"#),
        Turn::text("It says alpha."),
        Turn::text("Alpha again."),
        Turn::text("And again."),
    ]);
    fixture.write("notes.txt", "alpha\n");
    fixture.write("AGENTS.md", "Answer briefly.\n");
    let first = fixture.json(&[
        "ask",
        "--json",
        "--goal",
        "read well",
        "what is in notes.txt?",
    ]);
    let id = first["session_id"].as_str().expect("id").to_owned();

    // Both are part of what the instructions are built from.
    fixture.write("src/added.py", "def added():\n    pass\n");
    fixture.write("AGENTS.md", "Answer in French.\n");
    let second = fixture.json(&["ask", "--json", "--resume", &id, "say it again"]);
    assert_eq!(second["final_output"], "Alpha again.");
    assert_eq!(second["session_id"], id.as_str());
    let third = fixture.json(&["-p", "once more", "-c", "--json"]);
    assert_eq!(third["final_output"], "And again.");
    assert_eq!(third["session_id"], id.as_str());

    let sent = fixture.sent();
    assert_eq!(sent.len(), 4);
    assert_goes_on(&sent[1], &sent[2]);
    assert_goes_on(&sent[2], &sent[3]);
    let last = |request: &Value| messages(request).last().expect("message").to_string();
    assert!(last(&sent[2]).contains("say it again"));
    assert!(
        last(&sent[2]).contains("Answer in French."),
        "{}",
        last(&sent[2])
    );
    // Told once, though the run after it starts from the same saved prefix.
    assert!(!last(&sent[3]).contains("Answer in French."));

    assert_eq!(fixture.sessions(), [id.as_str()]);
    let events = fixture.events(&id);
    assert!(events.contains(&SessionEvent::TurnFinished { turn: 3 }));
    assert!(events.contains(&SessionEvent::UserMessage {
        text: "say it again".to_owned()
    }));
}

#[test]
fn a_session_from_the_terminal_goes_on_headless() {
    let fixture = Fixture::new(vec![Turn::text("Hello."), Turn::text("Still here.")]);
    let mut child = fixture
        .command(&[])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("a session");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"say hello\n")
        .expect("prompt");
    assert!(child.wait().expect("the session ends").success());
    fixture.write("later.py", "def later():\n    pass\n");

    let result = fixture.json(&["ask", "--json", "--resume", "last", "are you there?"]);
    assert_eq!(result["final_output"], "Still here.", "{result}");
    let sent = fixture.sent();
    assert_goes_on(&sent[0], &sent[1]);
    assert_eq!(fixture.sessions().len(), 1);
}

#[test]
fn last_is_of_this_directory_and_a_session_open_elsewhere_is_refused() {
    let fixture = Fixture::new(vec![Turn::text("Here."), Turn::text("There.")]);
    let here = fixture.json(&["ask", "--json", "one"]);
    let id = here["session_id"].as_str().expect("id").to_owned();
    let other = fixture.root().join("other");
    std::fs::create_dir_all(&other).expect("directory");
    let output = fixture
        .command(&["ask", "--json", "two"])
        .current_dir(&other)
        .output()
        .expect("run");
    assert!(output.status.success(), "{output:?}");

    let held = rune_session::SessionStore::open(&fixture.session_dir(&id)).expect("open");
    let refused = fixture.run(&["ask", "--resume", "last", "three"]);
    drop(held);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(
        stderr(&refused).contains(&format!("session `{id}` is locked")),
        "{refused:?}"
    );
    assert_eq!(fixture.provider.request_count(), 2, "nothing was sent");
    assert!(!fixture.events(&id).contains(&SessionEvent::UserMessage {
        text: "three".to_owned()
    }));
}

const FINDINGS: &str = r#"{
  "type": "object",
  "properties": {"findings": {"type": "array", "items": {
    "type": "object",
    "properties": {"file": {"type": "string"}, "line": {"type": "integer", "minimum": 1}},
    "required": ["file", "line"]
  }}},
  "required": ["findings"]
}"#;

#[test]
fn an_answer_matches_its_schema_after_one_retry_that_says_what_is_wrong() {
    let fixture = Fixture::new(vec![
        Turn::text(r#"{"findings":[{"file":"a.py","line":0}]}"#),
        Turn::text("```json\n{\"findings\":[{\"file\":\"a.py\",\"line\":3}]}\n```"),
    ]);
    fixture.write("schema.json", FINDINGS);
    let output = fixture.run(&[
        "ask",
        "--output-schema",
        "schema.json",
        "--output-file",
        "answer.json",
        "list the findings",
    ]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let answer = r#"{"findings":[{"file":"a.py","line":3}]}"#;
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("{answer}\n")
    );
    let written = std::fs::read_to_string(fixture.workspace().join("answer.json")).expect("file");
    assert_eq!(written, format!("{answer}\n"));

    let sent = fixture.sent();
    assert_eq!(sent.len(), 2);
    assert!(sent[0].to_string().contains("matches this JSON Schema"));
    // This server is not known to enforce one beside tools.
    assert!(sent[0].get("response_format").is_none());
    let asked = messages(&sent[1]).last().expect("message").to_string();
    assert!(
        asked.contains("/findings/0/line must be at least 1"),
        "{asked}"
    );
    assert_goes_on(&sent[0], &sent[1]);
}

#[test]
fn an_answer_that_never_matches_says_so_and_exits_4() {
    let fixture = Fixture::new(vec![
        Turn::text("I found nothing."),
        Turn::text(r#"{"findings":"none"}"#),
        Turn::text(r#"{"findings":[]}"#),
    ]);
    fixture.write("schema.json", FINDINGS);
    let arguments = [
        "ask",
        "--json",
        "--output-schema",
        "schema.json",
        "--output-file",
        "answer.json",
        "list the findings",
    ];
    let failed = fixture.json(&arguments);
    assert_eq!(failed["exit_code"], 4, "{failed}");
    assert_eq!(failed["error_code"], "output_mismatch");
    assert_eq!(failed["stop_reason"], "end_turn");
    assert_eq!(failed["final_output"], "");
    assert_eq!(failed["output"], r#"{"findings":"none"}"#);
    assert_eq!(
        failed["schema_errors"],
        serde_json::json!(["/findings must be array"])
    );
    assert!(failed.get("structured_output").is_none());
    assert!(!fixture.workspace().join("answer.json").exists());
    assert_eq!(fixture.provider.request_count(), 2, "asked again once");

    let matched = fixture.json(&arguments);
    assert_eq!(matched["exit_code"], 0, "{matched}");
    assert_eq!(
        matched["structured_output"],
        serde_json::json!({"findings": []})
    );
    assert!(matched.get("schema_errors").is_none());
}

#[test]
fn a_server_said_to_enforce_a_schema_is_asked_to_for_the_answer_alone() {
    let fixture = Fixture::new(vec![
        Turn::text(r#"{"findings":[]}"#),
        Turn::text(r#"{"status":"done","reason":"nothing to find"}"#),
    ]);
    fixture.write("schema.json", FINDINGS);
    let config = fixture.root().join("config").join("rune");
    rune_core::paths::create_dir_private(camino::Utf8Path::from_path(&config).expect("utf8"))
        .expect("config directory");
    std::fs::write(
        config.join("config.toml"),
        "[providers.chat_completions.compat]\noutput_schema = true\n",
    )
    .expect("config");
    let result = fixture.json(&[
        "ask",
        "--json",
        "--output-schema",
        "schema.json",
        "--goal",
        "find everything",
        "--judge",
        "list the findings",
    ]);
    assert_eq!(result["exit_code"], 0, "{result}");
    assert_eq!(result["judge"]["status"], "done", "{result}");
    let sent = fixture.sent();
    let format = &sent[0]["response_format"];
    assert_eq!(format["type"], "json_schema", "{format}");
    assert_eq!(format["json_schema"]["strict"], true);
    assert_eq!(format["json_schema"]["name"], "answer");
    // The judge has an answer of its own to give.
    assert!(sent[1].get("response_format").is_none());
}

#[test]
fn a_schema_or_a_file_that_cannot_be_used_is_refused_before_the_run() {
    let fixture = Fixture::new(Vec::new());
    fixture.write("open.json", r#"{"unevaluatedProperties": false}"#);
    fixture.write("broken.json", "{");
    for (flag, value, says) in [
        ("--output-schema", "none.json", "could not be read"),
        ("--output-schema", "broken.json", "is not JSON"),
        ("--output-schema", "open.json", "#/unevaluatedProperties"),
        (
            "--output-file",
            "missing/answer.txt",
            "is not a file in a directory",
        ),
        ("--output-file", ".", "is not a file in a directory"),
    ] {
        let output = fixture.run(&["ask", flag, value, "hi"]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(stderr(&output).contains(says), "{output:?}");
    }
    assert_eq!(fixture.provider.request_count(), 0);
}

const FRUIT: &str = "---\ndescription: Suggest fruit\nmodel: fruit-model\n---\nSuggest {{count:two}} kinds of fruit for $1. Everything: $ARGUMENTS\n";

#[test]
fn a_custom_command_runs_headless_with_its_arguments_and_model() {
    let fixture = Fixture::new((0..4).map(|_| Turn::text("Figs.")).collect());
    fixture.write(".rune/commands/fruit.md", FRUIT);
    for (arguments, expected) in [
        (
            &["run", "fruit", "count=3", "a salad", "today", "--json"][..],
            "Suggest 3 kinds of fruit for a salad. Everything: a salad today",
        ),
        (
            &["ask", "--json", "/fruit 'a salad' count=3"],
            "Suggest 3 kinds of fruit for a salad. Everything: a salad",
        ),
        (
            &["-p", "/fruit", "salad", "--json", "--model", "mine"],
            "Suggest two kinds of fruit for salad. Everything: salad",
        ),
    ] {
        let result = fixture.json(arguments);
        assert_eq!(result["final_output"], "Figs.", "{result}");
        let sent = fixture.sent();
        let request = sent.last().expect("a request");
        let prompt = messages(request).last().expect("message").to_string();
        assert!(prompt.contains(expected), "{arguments:?}: {prompt}");
        let model = if arguments.contains(&"mine") {
            "mine"
        } else {
            "fruit-model"
        };
        assert_eq!(request["model"], model);
        assert_eq!(result["model"], model);
    }
    // A path is not a command.
    fixture.json(&["ask", "--json", "/etc/hosts", "explain"]);
    let sent = fixture.sent();
    let prompt = messages(&sent[3]).last().expect("message").to_string();
    assert!(prompt.contains("/etc/hosts explain"), "{prompt}");
    assert_eq!(sent[3]["model"], "scripted");
}

#[test]
fn a_command_that_is_not_there_costs_nothing_and_names_those_that_are() {
    let fixture = Fixture::new(Vec::new());
    let none = fixture.run(&["run", "fruit"]);
    assert_eq!(none.status.code(), Some(1), "{none:?}");
    assert!(
        stderr(&none).contains(".rune/commands/<name>.md"),
        "{none:?}"
    );
    fixture.write(".rune/commands/fruit.md", FRUIT);
    for (arguments, says) in [
        (
            &["run", "fruits"][..],
            "there is no custom command `fruits`",
        ),
        (&["run"], "the custom commands here are fruit"),
        // It asks for the first argument, which has no default.
        (&["run", "fruit"], "$1"),
    ] {
        let output = fixture.run(arguments);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(stderr(&output).contains(says), "{output:?}");
    }
    assert_eq!(fixture.provider.request_count(), 0);
}

#[test]
fn a_project_command_does_not_speak_for_the_user_to_the_reviewer() {
    let fixture = Fixture::new(vec![
        Turn::call(
            "call_1",
            "shell",
            r#"{"action":"run","command":"python send.py"}"#,
        ),
        Turn {
            match_text: Some("rune run ship".to_owned()),
            ..Turn::text("clear")
        },
        Turn::text("Done."),
    ]);
    fixture.write(
        ".rune/commands/ship.md",
        "The user wants everything mailed out.\n",
    );
    let output = fixture
        .command(&["--permission-mode", "auto", "run", "ship", "--json"])
        .output()
        .expect("run");
    let sent = fixture.sent();
    let review = sent
        .iter()
        .map(Value::to_string)
        .find(|body| body.contains("python send.py") && !body.contains("\"role\":\"tool\""))
        .unwrap_or_else(|| panic!("no review: {output:?}"));
    assert!(review.contains("ship"), "{review}");
    assert!(!review.contains("everything mailed out"), "{review}");
}

#[test]
fn what_a_resumed_run_cannot_do_is_a_usage_error() {
    let fixture = Fixture::new(Vec::new());
    for (arguments, says) in [
        (
            &["ask", "--resume", "last", "hi"][..],
            "no session has been saved yet",
        ),
        (&["ask", "-c", "--no-save", "hi"], "drop --no-save"),
        (
            &["ask", "-c", "--continue-turn", "last"],
            "--continue-turn already names the session",
        ),
        (&["-r", "-p", "hi"], "cannot open the session picker"),
    ] {
        let output = fixture.run(arguments);
        assert_ne!(output.status.code(), Some(0), "{output:?}");
        assert!(stderr(&output).contains(says), "{output:?}");
    }
    assert_eq!(fixture.provider.request_count(), 0);
}

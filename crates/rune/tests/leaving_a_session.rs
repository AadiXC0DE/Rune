//! What a terminal session takes along to the next one, and what it leaves:
//! `/new`, `/fork`, `/rewind` and `/resume` in a folder without a repository.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod support;
use support::CommandExt as _;

use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use camino::Utf8PathBuf;
use rune_core::id::SessionId;
use rune_core::paths::Paths;
use rune_session::{SessionEvent, SessionStore};
use rune_testkit::scripted::{ScriptedProvider, Turn};

/// A folder that is no repository, and where an isolated run keeps its state.
struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("root");
        std::fs::create_dir(root.path().join("work")).expect("workspace");
        Self { root }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.root.path().join("work").join(name)
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.file(name);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
        std::fs::write(path, text).expect("file");
    }

    fn read(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.file(name)).ok()
    }

    fn paths(&self) -> Paths {
        let root = Utf8PathBuf::from_path_buf(self.root.path().to_owned()).expect("utf8");
        Paths {
            state_root: root.join("state"),
            config_root: root.join("config/rune"),
            data_root: root.join("data/rune"),
        }
    }

    /// The ids of the saved sessions, oldest name first.
    fn sessions(&self) -> Vec<String> {
        let mut ids: Vec<String> = std::fs::read_dir(self.paths().sessions_dir())
            .expect("sessions")
            .map(|entry| {
                let name = entry.expect("session").file_name();
                name.to_string_lossy().into_owned()
            })
            .collect();
        ids.sort();
        ids
    }

    /// Runs a session with `args` over `lines`, and returns what it printed with
    /// the body of each request.
    fn run(&self, args: &[&str], turns: Vec<Turn>, lines: &[&str]) -> (String, Vec<String>) {
        let provider = ScriptedProvider::start(turns);
        let root = self.root.path();
        let mut child = Command::new(env!("CARGO_BIN_EXE_rune"))
            .isolated_env()
            .with_external_programs()
            .env("HOME", root)
            .env("RUNE_HOME", root.join("state"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("RUNE_PROVIDER", "chat_completions")
            .env("RUNE_BASE_URL", provider.base_url())
            .env("RUNE_MODEL", "fixture-model")
            .env("OPENAI_API_KEY", "fixture-key")
            .current_dir(root.join("work"))
            .args(["--accessible", "--permission-mode", "full-access"])
            .args(args)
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
        assert!(
            output.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let bodies = provider
            .requests()
            .into_iter()
            .map(|request| request.body)
            .collect();
        (stdout, bodies)
    }

    /// Saves a session that holds `events`.
    fn save(&self, events: Vec<SessionEvent>) -> SessionId {
        let id = SessionId::generate();
        let store = SessionStore::create(&self.paths(), &id).expect("session");
        let workspace = self.file("").canonicalize().expect("workspace");
        store
            .append(SessionEvent::WorkspaceSet {
                workspace: workspace.to_string_lossy().into_owned(),
            })
            .expect("workspace");
        for event in events {
            store.append(event).expect("event");
        }
        id
    }
}

/// The replies of a turn that writes `text` to `name`, the reminder to check
/// included.
fn writes(name: &str, text: &str) -> Vec<Turn> {
    let arguments = serde_json::json!({ "path": name, "content": text });
    vec![
        Turn::call(
            &format!("write_{name}"),
            "write_file",
            &arguments.to_string(),
        ),
        Turn::text(&format!("Wrote {name}.")),
        Turn::text("Nothing to run."),
    ]
}

/// The same for a file that is there already, which takes the call twice.
fn replaces(name: &str, text: &str) -> Vec<Turn> {
    let first = writes(name, text)[0].clone();
    [vec![first], writes(name, text)].concat()
}

#[test]
fn undo_leaves_the_files_of_the_conversation_before() {
    for leave in ["/new", "/fork", "/rewind 1 conversation"] {
        let fixture = Fixture::new();
        fixture.write("kept.txt", "zero\n");
        let turns = [
            writes("x.txt", "x\n"),
            replaces("kept.txt", "one\n"),
            writes("y.txt", "y\n"),
            replaces("kept.txt", "two\n"),
        ]
        .concat();
        let (shown, _) = fixture.run(
            &[],
            turns,
            &[
                "make x",
                "edit",
                leave,
                "make y",
                "edit again",
                "/undo",
                "/undo",
            ],
        );
        assert_eq!(fixture.read("y.txt"), None, "{leave}: {shown}");
        assert_eq!(
            fixture.read("x.txt").as_deref(),
            Some("x\n"),
            "{leave}: {shown}"
        );
        assert_eq!(
            fixture.read("kept.txt").as_deref(),
            Some("one\n"),
            "{leave}: {shown}"
        );
        assert!(shown.contains("nothing to undo"), "{leave}: {shown}");
    }
}

#[test]
fn undo_in_a_session_opened_again_takes_back_its_own_files() {
    let fixture = Fixture::new();
    fixture.run(&[], writes("x.txt", "x\n"), &["make x"]);
    let first = fixture.sessions()[0].clone();
    let resume = format!("/resume {first}");
    // From another session, and what it changes from then on is saved with it.
    let turns = [writes("y.txt", "y\n"), writes("z.txt", "z\n")].concat();
    let (shown, _) = fixture.run(&[], turns, &["make y", &resume, "/undo", "make z"]);
    assert_eq!(fixture.read("x.txt"), None, "{shown}");
    assert_eq!(fixture.read("y.txt").as_deref(), Some("y\n"), "{shown}");
    let (shown, _) = fixture.run(&["resume", &first], Vec::new(), &["/undo"]);
    assert_eq!(fixture.read("z.txt"), None, "{shown}");
    assert_eq!(fixture.read("y.txt").as_deref(), Some("y\n"), "{shown}");
}

fn user(text: &str) -> SessionEvent {
    SessionEvent::UserMessage { text: text.into() }
}

fn call(id: &str) -> SessionEvent {
    SessionEvent::ToolCall {
        call_id: id.into(),
        name: "shell".into(),
        arguments: r#"{"action":"run","command":"sleep 9"}"#.into(),
    }
}

/// A conversation whose process died while its second of two calls ran.
fn killed_in_a_call() -> Vec<SessionEvent> {
    vec![
        user("build it"),
        SessionEvent::TurnStarted { turn: 1 },
        call("a"),
        call("b"),
        SessionEvent::ToolResult {
            call_id: "a".into(),
            ok: true,
            output: "done".into(),
        },
    ]
}

#[test]
fn a_session_killed_in_a_call_can_still_branch() {
    let went_on = [
        killed_in_a_call(),
        vec![
            user("go on"),
            SessionEvent::TurnStarted { turn: 2 },
            SessionEvent::AssistantMessage {
                turn: 2,
                text: "Went on.".into(),
            },
            SessionEvent::TurnFinished { turn: 2 },
            user("and then"),
            SessionEvent::TurnStarted { turn: 3 },
            SessionEvent::AssistantMessage {
                turn: 3,
                text: "Then too.".into(),
            },
            SessionEvent::TurnFinished { turn: 3 },
        ],
    ]
    .concat();
    for (events, command, kept) in [
        (went_on.clone(), "/rewind 1 conversation", "Went on."),
        (went_on.clone(), "/rewind 2 conversation", "build it"),
        (went_on, "/fork", "Then too."),
        (killed_in_a_call(), "/fork", "build it"),
    ] {
        let fixture = Fixture::new();
        let id = fixture.save(events);
        let (shown, bodies) = fixture.run(
            &["resume", id.as_str()],
            vec![Turn::text("Here.")],
            &[command, "next"],
        );
        assert!(shown.contains("forked into session"), "{command}:\n{shown}");
        assert_eq!(fixture.sessions().len(), 2, "{command}:\n{shown}");
        assert!(bodies[0].contains(kept), "{command}: {}", bodies[0]);
        assert!(bodies[0].contains("interrupted: the run stopped"));
    }
}

#[test]
fn files_stay_when_the_conversation_cannot_go_back() {
    let fixture = Fixture::new();
    let made = Command::new("git")
        .args(["init", "-q"])
        .current_dir(fixture.file(""))
        .status()
        .expect("git is required for checkpoints");
    assert!(made.success());
    // A log with a call that has no name cannot be branched.
    let result = SessionEvent::ToolResult {
        call_id: String::new(),
        ok: true,
        output: "done".into(),
    };
    let id = fixture.save(vec![
        user("build it"),
        SessionEvent::TurnStarted { turn: 1 },
        call(""),
        result,
        SessionEvent::AssistantMessage {
            turn: 1,
            text: "Built.".into(),
        },
        SessionEvent::TurnFinished { turn: 1 },
    ]);
    let (shown, _) = fixture.run(
        &["resume", id.as_str()],
        writes("x.txt", "x\n"),
        &["make x", "/rewind 1 both"],
    );
    assert!(shown.contains("could not rewind"), "{shown}");
    assert_eq!(fixture.read("x.txt").as_deref(), Some("x\n"), "{shown}");
    assert_eq!(fixture.sessions().len(), 1, "{shown}");
}

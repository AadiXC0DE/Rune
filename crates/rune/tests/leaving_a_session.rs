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

/// The instructions a request opens with.
fn instructions(body: &str) -> String {
    let body: serde_json::Value = serde_json::from_str(body).expect("request");
    let first = &body["messages"][0];
    assert_eq!(first["role"], "system", "{body}");
    first["content"].to_string()
}

#[test]
fn undo_leaves_the_files_of_the_conversation_before() {
    for leave in ["/new", "/fork", "/rewind 1 conversation"] {
        let fixture = Fixture::new();
        fixture.write("kept.dat", "zero\n");
        let turns = [
            writes("x.dat", "x\n"),
            replaces("kept.dat", "one\n"),
            writes("y.dat", "y\n"),
            replaces("kept.dat", "two\n"),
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
        assert_eq!(fixture.read("y.dat"), None, "{leave}: {shown}");
        assert_eq!(
            fixture.read("x.dat").as_deref(),
            Some("x\n"),
            "{leave}: {shown}"
        );
        assert_eq!(
            fixture.read("kept.dat").as_deref(),
            Some("one\n"),
            "{leave}: {shown}"
        );
        assert!(shown.contains("nothing to undo"), "{leave}: {shown}");
    }
}

#[test]
fn undo_in_a_session_opened_again_takes_back_its_own_files() {
    let fixture = Fixture::new();
    fixture.run(&[], writes("x.dat", "x\n"), &["make x"]);
    let first = fixture.sessions()[0].clone();
    let resume = format!("/resume {first}");
    // From another session, and what it changes from then on is saved with it.
    let turns = [writes("y.dat", "y\n"), writes("z.dat", "z\n")].concat();
    let (shown, _) = fixture.run(&[], turns, &["make y", &resume, "/undo", "make z"]);
    assert_eq!(fixture.read("x.dat"), None, "{shown}");
    assert_eq!(fixture.read("y.dat").as_deref(), Some("y\n"), "{shown}");
    let (shown, _) = fixture.run(&["resume", &first], Vec::new(), &["/undo"]);
    assert_eq!(fixture.read("z.dat"), None, "{shown}");
    assert_eq!(fixture.read("y.dat").as_deref(), Some("y\n"), "{shown}");
}

#[test]
fn an_unchanged_project_opens_the_next_conversation_with_the_same_bytes() {
    let fixture = Fixture::new();
    fixture.write("AGENTS.md", "- always use tabs\n");
    fixture.write("src/main.py", "def main():\n    pass\n");
    fixture.write(
        ".rune/skills/tidy/SKILL.md",
        "---\nname: tidy\ndescription: Tidies up.\n---\nTidy.\n",
    );
    let turns = vec![Turn::text("One."), Turn::text("Two."), Turn::text("Three.")];
    let (shown, bodies) = fixture.run(&[], turns, &["hello", "go on", "/new", "hello"]);
    assert_eq!(bodies.len(), 3, "{shown}");
    assert!(instructions(&bodies[0]).contains("always use tabs"));
    assert!(instructions(&bodies[0]).contains("Tidies up."));
    assert_eq!(bodies[0], bodies[2]);
}

#[test]
fn a_new_conversation_opens_with_the_project_as_it_is_now() {
    let fixture = Fixture::new();
    fixture.write("AGENTS.md", "- always use tabs\n");
    let turns = vec![Turn::text("One."), Turn::text("Two."), Turn::text("Three.")];
    let lines = [
        "hello",
        "# always use pnpm",
        "y",
        "go on",
        "/new",
        "hello again",
    ];
    let (shown, bodies) = fixture.run(&[], turns, &lines);
    assert_eq!(bodies.len(), 3, "{shown}");
    assert!(!instructions(&bodies[1]).contains("always use pnpm"));
    assert!(bodies[1].contains("added a note to AGENTS.md"));
    assert!(
        instructions(&bodies[2]).contains("always use pnpm"),
        "{}",
        bodies[2]
    );
    assert!(!bodies[2].contains("context-update"), "{}", bodies[2]);
}

#[test]
fn a_goal_stays_with_the_conversation_it_was_set_in() {
    let fixture = Fixture::new();
    let one = || vec![Turn::text("One."), Turn::text("Two.")];
    fixture.run(&[], one(), &["/goal fix the parser", "hello"]);
    let first = fixture.sessions()[0].clone();
    // Told in the instructions of a resumed session, and not in the next one's.
    let (shown, bodies) = fixture.run(&["resume", &first], one(), &["go on", "/new", "hello"]);
    assert!(
        instructions(&bodies[0]).contains("fix the parser"),
        "{shown}"
    );
    assert!(!bodies[1].contains("fix the parser"), "{}", bodies[1]);
    // One that no message has carried yet is not carried over either.
    let lines = [
        "/goal write the docs",
        "/pin keep it short",
        "/new",
        "hello",
    ];
    let (shown, bodies) = fixture.run(&[], one(), &lines);
    assert_eq!(bodies.len(), 1, "{shown}");
    assert!(!bodies[0].contains("write the docs"), "{}", bodies[0]);
    assert!(!bodies[0].contains("keep it short"), "{}", bodies[0]);
    // And the one of a session opened again is its own.
    let lines = [
        "/goal write the docs",
        "hello",
        &format!("/resume {first}"),
        "go on",
    ];
    let (shown, bodies) = fixture.run(&[], one(), &lines);
    assert_eq!(bodies.len(), 2, "{shown}");
    assert!(
        instructions(&bodies[1]).contains("fix the parser"),
        "{}",
        bodies[1]
    );
    assert!(!bodies[1].contains("write the docs"), "{}", bodies[1]);
}

#[test]
fn a_session_opened_again_opens_with_the_bytes_it_was_started_with() {
    let fixture = Fixture::new();
    fixture.write("AGENTS.md", "- always use tabs\n");
    let (_, before) = fixture.run(&[], vec![Turn::text("One.")], &["hello"]);
    let first = fixture.sessions()[0].clone();
    fixture.write("AGENTS.md", "- always use spaces\n");
    let turns = vec![Turn::text("Two."), Turn::text("Three.")];
    let (shown, bodies) = fixture.run(
        &[],
        turns,
        &["another", &format!("/resume {first}"), "go on"],
    );
    assert_eq!(bodies.len(), 2, "{shown}");
    assert!(instructions(&bodies[0]).contains("always use spaces"));
    // The provider's cache still holds, and what changed is told in the message.
    assert_eq!(instructions(&bodies[1]), instructions(&before[0]));
    assert!(bodies[1].contains("always use spaces"), "{}", bodies[1]);
}

#[test]
fn the_profile_in_use_opens_the_next_conversation_too() {
    let fixture = Fixture::new();
    fixture.write(
        ".rune/agents/critic.md",
        "---\ndescription: criticizes\n---\nOnly criticize.\n",
    );
    let turns = vec![Turn::text("One."), Turn::text("Two.")];
    let (shown, bodies) = fixture.run(&[], turns, &["/agent critic", "hello", "/new", "hello"]);
    assert_eq!(bodies.len(), 2, "{shown}");
    assert!(
        instructions(&bodies[1]).contains("Only criticize."),
        "{}",
        bodies[1]
    );
}

#[test]
fn a_failed_message_is_not_sent_again_in_the_next_conversation() {
    let fixture = Fixture::new();
    let turns = vec![
        Turn::http_error(400, r#"{"error":{"message":"broken request"}}"#),
        Turn::text("One."),
    ];
    let (shown, bodies) = fixture.run(&[], turns, &["the old message", "/new", "", "/retry"]);
    assert_eq!(bodies.len(), 1, "{shown}");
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
        writes("x.dat", "x\n"),
        &["make x", "/rewind 1 both"],
    );
    assert!(shown.contains("could not rewind"), "{shown}");
    assert_eq!(fixture.read("x.dat").as_deref(), Some("x\n"), "{shown}");
    assert_eq!(fixture.sessions().len(), 1, "{shown}");
}

/// The title is what the list of sessions calls it, and it comes from the first
/// prompt of each.
#[test]
fn a_conversation_started_with_new_gets_a_title_of_its_own() {
    let fixture = Fixture::new();
    fixture.run(
        &[],
        vec![Turn::text("one"), Turn::text("two"), Turn::text("three")],
        &["count the files", "/new", "sort the names", "and again"],
    );
    let mut titles: Vec<String> = fixture
        .sessions()
        .iter()
        .flat_map(|id| {
            let log = fixture.paths().sessions_dir().join(id).join("events.jsonl");
            let text = std::fs::read_to_string(log).expect("log");
            text.lines()
                .filter(|line| line.contains("\"title_set\""))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect();
    titles.sort_by_key(|line| line.contains("sort the names"));
    assert_eq!(titles.len(), 2, "{titles:?}");
    assert!(titles[0].contains("count the files"), "{titles:?}");
    assert!(titles[1].contains("sort the names"), "{titles:?}");
}

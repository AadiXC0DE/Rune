//! R-170: only an explicit /goal creates a persistent session objective.
#![allow(clippy::expect_used)]

mod support;
use support::CommandExt as _;
use support::terminal::Place;

use std::io::Write as _;
use std::process::{Command, Stdio};

use camino::Utf8PathBuf;
use rune_core::id::SessionId;
use rune_core::paths::Paths;
use rune_session::{EVENTS_FILE, SessionEvent, SessionStore};
use rune_testkit::scripted::Turn;

struct Fixture {
    _dir: tempfile::TempDir,
    root: Utf8PathBuf,
    paths: Paths,
    id: SessionId,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("workspace");
        let root =
            Utf8PathBuf::from_path_buf(dir.path().canonicalize().expect("root")).expect("utf8");
        let paths = Paths {
            state_root: root.join("state"),
            config_root: root.join("config/rune"),
            data_root: root.join("data/rune"),
        };
        let id = SessionId::generate();
        let store = SessionStore::create(&paths, &id).expect("session");
        store
            .append(SessionEvent::WorkspaceSet {
                workspace: root.to_string(),
            })
            .expect("workspace");
        std::fs::write(root.join("fixture.toml"),
            "provider = \"chat_completions\"\nbase_url = \"http://127.0.0.1:1/v1\"\n[models.chat_completions]\nid = \"fixture-model\"\n")
            .expect("config");
        Self {
            _dir: dir,
            root,
            paths,
            id,
        }
    }

    fn run(&self, input: &str) -> String {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rune"))
            .isolated_env()
            .env("HOME", &self.root)
            .env("RUNE_HOME", &self.paths.state_root)
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("RUNE_CONFIG", self.root.join("fixture.toml"))
            .env("OPENAI_API_KEY", "fixture-key")
            .current_dir(&self.root)
            .args(["--offline", "--accessible", "resume", self.id.as_str()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("CLI");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(input.as_bytes())
            .expect("commands");
        let output = child.wait_with_output().expect("output");
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).expect("stdout")
    }

    fn log(&self) -> Vec<u8> {
        std::fs::read(self.paths.session_dir(&self.id).join(EVENTS_FILE)).expect("log")
    }
}

#[test]
fn an_explicit_goal_is_identical_after_process_restart_and_queries_do_not_write() {
    let fixture = Fixture::new();
    let objective = "Fix café parsing with \"quoted\" inputs and 日本語";
    let first = fixture.run(&format!("/goal {objective}\n/quit\n"));
    let expected = format!("Notice: active objective: {objective}");
    assert!(first.lines().any(|line| line == expected), "{first}");
    let state =
        rune_session::load_read_only(&fixture.paths.session_dir(&fixture.id)).expect("state");
    assert_eq!(state.turns, 0, "setting a goal must not run a model turn");
    assert_eq!(
        state.events.last().expect("goal event").event,
        SessionEvent::ObjectiveSet {
            objective: objective.to_owned()
        }
    );
    std::fs::remove_file(fixture.paths.session_dir(&fixture.id).join("session.json"))
        .expect("remove disposable metadata");
    let before = fixture.log();
    let restarted = fixture.run("/goal\n/goal\n/quit\n");
    assert_eq!(
        restarted.lines().filter(|line| *line == expected).count(),
        2,
        "{restarted}"
    );
    assert_eq!(fixture.log(), before, "inspection must not append events");

    let fresh = fixture.run("/new\n/goal\n/quit\n");
    assert!(fresh.contains("Notice: no active objective"), "{fresh}");
}

#[test]
fn the_judge_follows_the_goal_command_and_is_not_saved() {
    let fixture = Fixture::new();
    let usage = "usage: /goal --judge [--budget <positive tokens>] <objective>";
    let none = fixture.run("/goal --judge\n/quit\n");
    assert!(none.contains(usage), "{none}");
    assert!(!none.contains("no active objective"), "{none}");
    assert!(!none.contains("judge: on"), "{none}");

    let set = fixture.run("/goal --judge First\n/goal\n/goal Second\n/goal\n/quit\n");
    assert_eq!(set.matches("judge: on").count(), 2, "{set}");
    assert_eq!(set.matches("active objective: Second").count(), 2, "{set}");

    let restarted = fixture.run("/goal\n/quit\n");
    assert!(!restarted.contains("judge: on"), "{restarted}");

    let enabled = fixture.run("/goal --judge\n/goal\n/quit\n");
    assert_eq!(enabled.matches("judge: on").count(), 2, "{enabled}");
    assert!(enabled.contains("active objective: Second"), "{enabled}");
}

#[test]
fn an_ordinary_prompt_creates_no_objective_even_when_it_mentions_a_goal() {
    let fixture = Fixture::new();
    let output = fixture.run("Please set a goal to fix this parser\n/goal\n/quit\n");
    assert!(output.contains("Notice: no active objective"), "{output}");
    let state =
        rune_session::load_read_only(&fixture.paths.session_dir(&fixture.id)).expect("state");
    assert!(state.events.iter().any(|frame| matches!(&frame.event,
        SessionEvent::UserMessage { text } if text == "Please set a goal to fix this parser")));
    assert!(
        state
            .events
            .iter()
            .all(|frame| !matches!(frame.event, SessionEvent::ObjectiveSet { .. }))
    );
    let before = fixture.log();
    let restarted = fixture.run("/goal\n/quit\n");
    assert!(
        restarted.contains("Notice: no active objective"),
        "{restarted}"
    );
    assert_eq!(fixture.log(), before);
}

#[test]
fn an_explicit_budget_is_persisted_displayed_and_enforced_by_the_cli() {
    let fixture = Fixture::new();
    let first = fixture.run("/goal --budget 30 Fix café parsing\n/quit\n");
    assert!(
        first.contains("Notice: objective tokens: 0/30; 30 remaining"),
        "{first}"
    );
    let state =
        rune_session::load_read_only(&fixture.paths.session_dir(&fixture.id)).expect("state");
    assert_eq!(
        state.events.last().expect("budget event").event,
        SessionEvent::ObjectiveBudgetSet {
            objective: "Fix café parsing".to_owned(),
            token_budget: 30,
        }
    );
    let before = fixture.log();
    let invalid = fixture.run("/goal --budget 0 work\n/goal --budget 30\n/quit\n");
    assert!(
        invalid.contains("usage: /goal --budget <positive tokens> <objective>"),
        "{invalid}"
    );
    assert_eq!(
        fixture.log(),
        before,
        "invalid budgets must not replace the goal"
    );
    for used in [15, 30] {
        let store = SessionStore::open(&fixture.paths.session_dir(&fixture.id)).expect("store");
        store
            .append(SessionEvent::ObjectiveTokensRecorded { tokens: 15 })
            .expect("fixture usage");
        drop(store);
        let before = fixture.log();
        let restarted = fixture.run("/goal\n/quit\n");
        assert!(
            restarted.contains(&format!(
                "Notice: objective tokens: {used}/30; {} remaining",
                30 - used
            )),
            "{restarted}"
        );
        assert_eq!(fixture.log(), before, "queries must not change accounting");
    }
    let stopped = fixture.run("continue\n/quit\n");
    assert!(
        stopped.contains("exhausted the objective token budget"),
        "{stopped}"
    );
    let state =
        rune_session::load_read_only(&fixture.paths.session_dir(&fixture.id)).expect("state");
    assert!(
        state
            .events
            .iter()
            .all(|frame| !matches!(frame.event, SessionEvent::TurnFailed { .. })),
        "the budget must stop before the offline provider refusal"
    );
    let replaced = fixture.run("/goal --budget 20 New objective\n/quit\n");
    assert!(
        replaced.contains("Notice: objective tokens: 0/20; 20 remaining"),
        "{replaced}"
    );
}

#[test]
fn a_turn_short_of_its_goal_says_so_in_the_words_of_a_run() {
    let verdict = r#"{"status":"blocked","reason":"the server\n is not reachable.","next":""}"#;
    let turns = || vec![Turn::text("I tried."), Turn::text(verdict)];
    let place = Place::new(turns());
    let output = place.run(
        &["--accessible"],
        "/goal --budget 90000 --judge make it start\ngo on\n/quit\n",
    );
    let shown = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        shown.contains("active objective: make it start\n"),
        "{shown}"
    );
    assert!(shown.contains("judge: on"), "{shown}");
    let words = "the goal cannot be reached: the server is not reachable.";
    assert!(shown.contains(&format!("Warning: {words}\n")), "{shown}");
    assert!(!shown.contains("Hint: /goal --judge"), "{shown}");

    let place = Place::new(turns());
    let output = place.run(&["ask", "--goal", "make it start", "--judge", "go on"], "");
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        said.contains("the goal cannot be reached: the server"),
        "{said}"
    );
}

#[test]
fn a_goal_without_a_judge_names_it_once() {
    let place = Place::new(Vec::new());
    let output = place.run(
        &["--accessible"],
        "/goal\n/goal make it start\n/goal make it stop\n/quit\n",
    );
    let shown = String::from_utf8_lossy(&output.stdout).into_owned();
    assert_eq!(shown.matches("Hint: /goal --judge").count(), 1, "{shown}");
    // Right under what it is about.
    let mut after = shown
        .lines()
        .skip_while(|line| !line.contains("active objective: make it start"));
    assert!(
        after.nth(1).is_some_and(|line| line.starts_with("Hint: ")),
        "{shown}"
    );
}

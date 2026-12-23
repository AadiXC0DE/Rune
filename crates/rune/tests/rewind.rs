//! `/rewind` by number: the conversation, the files or both go back to before
//! a message, in a session without a full screen terminal.

#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rune_testkit::scripted::{ScriptedProvider, Turn};

/// A git repository, and the folders an isolated run keeps its state in.
struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("root");
        let work = root.path().join("work");
        std::fs::create_dir(&work).expect("workspace");
        let made = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&work)
            .status()
            .expect("git is required for checkpoints");
        assert!(made.success());
        std::fs::write(work.join("a.txt"), "a\n").expect("file");
        Self { root }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.root.path().join("work").join(name)
    }

    /// Runs a session over `lines` and returns what it printed with the
    /// messages of its last request.
    fn run(&self, turns: Vec<Turn>, lines: &[&str]) -> (String, String) {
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
        let last = provider
            .requests()
            .last()
            .map(|request| request.body.clone())
            .unwrap_or_default();
        (stdout, last)
    }
}

/// The replies of a turn that writes `name`, the reminder to check included.
fn makes(name: &str) -> Vec<Turn> {
    vec![
        Turn::call(
            &format!("write_{name}"),
            "write_file",
            &format!(r#"{{"path":"{name}","content":"made\n"}}"#),
        ),
        Turn::text(&format!("Made {name}.")),
        Turn::text("Nothing to run."),
    ]
}

fn exists(path: &Path) -> bool {
    path.try_exists().expect("path")
}

#[test]
fn the_files_alone_go_back_and_redo_brings_them_back() {
    for redo in [false, true] {
        let fixture = Fixture::new();
        let mut turns = makes("x.txt");
        turns.push(Turn::text("Talked."));
        turns.extend(makes("y.txt"));
        turns.push(Turn::text("Went on."));
        let mut lines = vec![
            "make x",
            "talk",
            "make y",
            "/rewind",
            "/rewind 2 files",
            "next",
        ];
        if redo {
            lines.push("/redo");
        }
        let (stdout, last) = fixture.run(turns, &lines);
        for row in [
            "1. make y (changed files)",
            "2. talk\n",
            "3. make x (changed files)",
            "restored the workspace to before turn 2",
            "deleted y.txt",
        ] {
            assert!(stdout.contains(row), "missing {row:?} in\n{stdout}");
        }
        assert!(exists(&fixture.file("x.txt")), "{stdout}");
        assert_eq!(exists(&fixture.file("y.txt")), redo, "{stdout}");
        // The conversation stays, and the model hears of the files.
        assert!(!stdout.contains("forked into session"), "{stdout}");
        assert!(last.contains("make y"), "{last}");
        assert!(
            last.contains("Files were restored to their state before turn 2."),
            "{last}"
        );
    }
}

#[test]
fn both_go_back_and_the_message_is_shown_again() {
    let fixture = Fixture::new();
    let mut turns = makes("x.txt");
    turns.extend(makes("y.txt"));
    turns.push(Turn::text("Went on."));
    let (stdout, last) = fixture.run(turns, &["make x", "make y", "/rewind 1 both", "next"]);
    assert!(stdout.contains("that message was:"), "{stdout}");
    assert!(
        stdout.contains("/redo there brings the files back"),
        "{stdout}"
    );
    assert!(!exists(&fixture.file("y.txt")), "{stdout}");
    assert!(exists(&fixture.file("x.txt")), "{stdout}");
    assert!(
        last.contains(r#""make x""#) && !last.contains(r#""make y""#),
        "{last}"
    );
    // The branch hears of the files that went back.
    assert!(
        last.contains("Files were restored to their state before turn 2."),
        "{last}"
    );
}

#[test]
fn undo_takes_back_only_what_this_conversation_changed() {
    // Turn numbers repeat in a branch and start over in a new session.
    for leave in ["/rewind 1 conversation", "/new"] {
        let fixture = Fixture::new();
        let mut turns = makes("x.txt");
        turns.extend(makes("y.txt"));
        let (stdout, _) = fixture.run(turns, &["make x", leave, "make y", "/undo"]);
        assert!(!exists(&fixture.file("y.txt")), "{leave}:\n{stdout}");
        assert!(exists(&fixture.file("x.txt")), "{leave}:\n{stdout}");
    }
}

#[test]
fn files_changed_outside_the_session_go_only_when_confirmed() {
    for confirmed in [false, true] {
        let fixture = Fixture::new();
        // The list waits for what the turn left behind to be recorded.
        let mut lines = vec![
            "make x",
            "/rewind",
            "!echo z > outside.txt",
            "/rewind 1 files",
        ];
        if confirmed {
            lines.push("/rewind 1 files confirm");
        }
        let (stdout, _) = fixture.run(makes("x.txt"), &lines);
        assert!(
            stdout.contains("these files changed outside this session"),
            "{stdout}"
        );
        assert!(stdout.contains("add confirm to restore anyway"), "{stdout}");
        assert_eq!(exists(&fixture.file("x.txt")), !confirmed, "{stdout}");
        assert_eq!(exists(&fixture.file("outside.txt")), !confirmed, "{stdout}");
    }
}

#[test]
fn a_wrong_number_or_word_changes_nothing() {
    let fixture = Fixture::new();
    let (stdout, _) = fixture.run(
        makes("x.txt"),
        &["/rewind 1", "make x", "/rewind 2 files", "/rewind 1 code"],
    );
    assert!(stdout.contains("nothing to rewind yet"), "{stdout}");
    assert!(
        stdout.contains("there is no message 2: this session has 1"),
        "{stdout}"
    );
    assert!(stdout.contains("usage: /rewind"), "{stdout}");
    assert!(exists(&fixture.file("x.txt")), "{stdout}");
}

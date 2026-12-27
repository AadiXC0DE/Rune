//! `/rewind` by number: the conversation, the files or both go back to before
//! a message, in a session without a full screen terminal. And what `/undo` and
//! `/rewind` leave of the user's own changes.

#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rune_testkit::routes::{Reply, RouteServer};
use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::json;

/// A git repository, and the folders an isolated run keeps its state in.
struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self::without_repository();
        let made = Command::new("git")
            .args(["init", "-q"])
            .current_dir(fixture.root.path().join("work"))
            .status()
            .expect("git is required for checkpoints");
        assert!(made.success());
        fixture
    }

    fn without_repository() -> Self {
        let root = tempfile::tempdir().expect("root");
        let work = root.path().join("work");
        std::fs::create_dir(&work).expect("workspace");
        std::fs::write(work.join("a.txt"), "a\n").expect("file");
        Self { root }
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.file(name)).expect("file")
    }

    fn file(&self, name: &str) -> PathBuf {
        self.root.path().join("work").join(name)
    }

    /// Runs a session over `lines` and returns what it printed with the
    /// messages of its last request.
    fn run(&self, turns: Vec<Turn>, lines: &[&str]) -> (String, String) {
        let provider = ScriptedProvider::start(turns);
        let stdout = self.session(&provider.base_url(), &[], lines);
        let last = provider
            .requests()
            .last()
            .map(|request| request.body.clone())
            .unwrap_or_default();
        (stdout, last)
    }

    /// Runs a session with a provider of the test's own and returns what it
    /// printed.
    fn session(&self, provider: &str, arguments: &[&str], lines: &[&str]) -> String {
        let root = self.root.path();
        let mut child = Command::new(env!("CARGO_BIN_EXE_rune"))
            .isolated_env()
            .with_external_programs()
            .env("HOME", root)
            .env("RUNE_HOME", root.join("state"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("RUNE_PROVIDER", "chat_completions")
            .env("RUNE_BASE_URL", provider)
            .env("RUNE_MODEL", "fixture-model")
            .env("OPENAI_API_KEY", "fixture-key")
            .current_dir(root.join("work"))
            .args(["--accessible", "--permission-mode", "full-access"])
            .args(arguments)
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
        stdout
    }

    /// A command of this Rune over the saved sessions.
    fn saved(&self, arguments: &[&str]) -> std::process::Output {
        let root = self.root.path();
        Command::new(env!("CARGO_BIN_EXE_rune"))
            .isolated_env()
            .with_external_programs()
            .env("HOME", root)
            .env("RUNE_HOME", root.join("state"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .current_dir(root.join("work"))
            .args(arguments)
            .output()
            .expect("CLI")
    }
}

/// Shows the model only the ends of an output of 20 KB.
const SMALL_RESULTS: [&str; 2] = ["--limit", "max_turn_result_bytes=4096"];

/// A model that prints a file when told `print <file>`, and reads the middle of
/// the n-th output, from 0, it was shown a part of when told `read <n>`.
fn reader() -> RouteServer {
    RouteServer::start(|asked| {
        let messages = asked.json()["messages"].clone();
        let last = messages.as_array().and_then(|all| all.last()).cloned();
        let last = last.unwrap_or_default();
        let said = last["content"].as_str().unwrap_or_default();
        let call = |name: &str, arguments: &serde_json::Value| {
            Reply::events(&[
                json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                    "index":0,"id":format!("call-{}", asked.body.len()),"type":"function",
                    "function":{"name":name,"arguments":arguments.to_string()}
                }]}}]}),
                json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
            ])
        };
        if last["role"] == "user"
            && let Some((_, file)) = said.split_once("print ")
        {
            let file = file.split_whitespace().next().unwrap_or_default();
            return call(
                "shell",
                &json!({"action": "run", "command": format!("cat {file}")}),
            );
        }
        if last["role"] == "user"
            && let Some((_, which)) = said.split_once("read ")
        {
            let which: usize = which[..1].parse().expect("a number");
            let mut handles: Vec<&str> = Vec::new();
            for part in asked.body.split("handle ").skip(1) {
                if let Some(handle) = part.get(..31).filter(|it| it.starts_with("result-"))
                    && !handles.contains(&handle)
                {
                    handles.push(handle);
                }
            }
            return call(
                "read_tool_result",
                &json!({"handle": handles[which], "offset": 9_900, "length": 400}),
            );
        }
        Reply::chat(&["Seen."], &json!({}))
    })
}

/// What the last call of the last request came back with.
fn last_result(provider: &RouteServer) -> String {
    let asked = provider.asked();
    let body = asked.last().expect("a request").json();
    let messages = body["messages"].as_array().expect("messages");
    let result = messages.iter().rev().find(|one| one["role"] == "tool");
    result.expect("a result")["content"].to_string()
}

#[test]
fn an_output_can_still_be_read_after_a_rewind() {
    let fixture = Fixture::new();
    let text = format!("{}MIDDLE{}", "a".repeat(10_000), "b".repeat(10_000));
    std::fs::write(fixture.file("big.txt"), text).expect("file");
    let provider = reader();
    let lines = ["print big.txt", "talk", "/rewind 1", "read 0"];
    let stdout = fixture.session(&provider.address(), &SMALL_RESULTS, &lines);
    let result = last_result(&provider);
    assert!(result.contains("MIDDLE"), "{result}\n{stdout}");
}

#[test]
fn a_fork_keeps_the_outputs_when_the_session_it_came_from_is_removed() {
    let fixture = Fixture::new();
    for (name, middle) in [("one.txt", "FIRST"), ("two.txt", "SECOND")] {
        let text = format!("{}{middle}{}", "a".repeat(10_000), "b".repeat(10_000));
        std::fs::write(fixture.file(name), text).expect("file");
    }
    let provider = reader();
    let lines = ["print one.txt", "/fork", "print two.txt"];
    let stdout = fixture.session(&provider.address(), &SMALL_RESULTS, &lines);
    let names = stdout.split_once("forked into session ").expect("forked").1;
    let (fork, rest) = names.split_once("; session ").expect("both named");
    let source = rest.split_whitespace().next().expect("a name");

    // Each session drops what is its own, and the other keeps all of it.
    let removed = fixture.saved(&["session", "delete", source]);
    assert!(removed.status.success(), "{removed:?}");
    for (which, middle) in [("read 0", "FIRST"), ("read 1", "SECOND")] {
        let arguments = [&SMALL_RESULTS[..], &["--resume", fork]].concat();
        let stdout = fixture.session(&provider.address(), &arguments, &[which]);
        let result = last_result(&provider);
        assert!(result.contains(middle), "{result}\n{stdout}");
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
        let mut turns = makes("x.dat");
        turns.push(Turn::text("Talked."));
        turns.extend(makes("y.dat"));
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
            "deleted y.dat",
        ] {
            assert!(stdout.contains(row), "missing {row:?} in\n{stdout}");
        }
        assert!(exists(&fixture.file("x.dat")), "{stdout}");
        assert_eq!(exists(&fixture.file("y.dat")), redo, "{stdout}");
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
    let mut turns = makes("x.dat");
    turns.extend(makes("y.dat"));
    turns.push(Turn::text("Went on."));
    let (stdout, last) = fixture.run(turns, &["make x", "make y", "/rewind 1 both", "next"]);
    assert!(stdout.contains("that message was:"), "{stdout}");
    assert!(
        stdout.contains("/redo there brings the files back"),
        "{stdout}"
    );
    assert!(!exists(&fixture.file("y.dat")), "{stdout}");
    assert!(exists(&fixture.file("x.dat")), "{stdout}");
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
        let mut turns = makes("x.dat");
        turns.extend(makes("y.dat"));
        let (stdout, _) = fixture.run(turns, &["make x", leave, "make y", "/undo"]);
        assert!(!exists(&fixture.file("y.dat")), "{leave}:\n{stdout}");
        assert!(exists(&fixture.file("x.dat")), "{leave}:\n{stdout}");
    }
}

#[test]
fn files_changed_outside_the_session_too_go_only_when_confirmed() {
    for confirmed in [false, true] {
        let fixture = Fixture::new();
        // The list waits for what the turn left behind to be recorded.
        let mut lines = vec![
            "make x",
            "/rewind",
            "!echo z >> x.dat",
            "!echo z > outside.txt",
            "/rewind 1 files",
        ];
        if confirmed {
            lines.push("/rewind 1 files confirm");
        }
        let (stdout, _) = fixture.run(makes("x.dat"), &lines);
        assert!(
            stdout.contains("these files changed outside this session"),
            "{stdout}"
        );
        assert!(stdout.contains("x.dat"), "{stdout}");
        assert!(stdout.contains("add confirm to restore anyway"), "{stdout}");
        assert_eq!(exists(&fixture.file("x.dat")), !confirmed, "{stdout}");
        // The session never touched this one.
        assert!(exists(&fixture.file("outside.txt")), "{stdout}");
        assert!(!stdout.contains("deleted outside.txt"), "{stdout}");
    }
}

#[test]
fn a_wrong_number_or_word_changes_nothing() {
    let fixture = Fixture::new();
    let (stdout, _) = fixture.run(
        makes("x.dat"),
        &["/rewind 1", "make x", "/rewind 2 files", "/rewind 1 code"],
    );
    assert!(stdout.contains("nothing to rewind yet"), "{stdout}");
    assert!(
        stdout.contains("there is no message 2: this session has 1"),
        "{stdout}"
    );
    assert!(stdout.contains("usage: /rewind"), "{stdout}");
    assert!(exists(&fixture.file("x.dat")), "{stdout}");
}

/// What the model does next: a call of a file tool, after the user saved a file
/// where there is one, or the end of its turn.
enum Step {
    Call(&'static str, serde_json::Value),
    Saved(PathBuf, &'static str, &'static str, serde_json::Value),
    Done,
}

fn write(path: &str, content: &str) -> Step {
    Step::Call("write_file", json!({"path": path, "content": content}))
}

/// A model that takes these steps, one with each request.
fn takes(steps: Vec<Step>) -> RouteServer {
    let next = std::sync::atomic::AtomicUsize::new(0);
    RouteServer::start(move |asked| {
        if !asked.line().starts_with("POST") {
            return Reply::missing();
        }
        let at = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (name, arguments) = match steps.get(at) {
            Some(Step::Call(name, arguments)) => (name, arguments),
            Some(Step::Saved(file, text, name, arguments)) => {
                std::fs::write(file, text).expect("the user's save");
                (name, arguments)
            }
            Some(Step::Done) | None => return Reply::chat(&["Done."], &json!({})),
        };
        Reply::events(&[
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                "index":0,"id":format!("call-{at}"),"type":"function",
                "function":{"name":name,"arguments":arguments.to_string()}
            }]}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ])
    })
}

/// A turn that writes `other.dat`, reads `a.txt` and replaces it, although the user
/// saved it meanwhile.
fn replaces_a_save(fixture: &Fixture) -> Vec<Step> {
    vec![
        write("other.dat", "x\n"),
        Step::Call("read_file", json!({"path": "a.txt"})),
        Step::Saved(
            fixture.file("a.txt"),
            "a\nmine\n",
            "write_file",
            json!({"path": "a.txt", "content": "b\n"}),
        ),
        write("a.txt", "b\n"),
        Step::Done,
    ]
}

#[test]
fn what_the_user_saved_during_a_turn_can_be_brought_back() {
    let fixture = Fixture::new();
    let model = takes(replaces_a_save(&fixture));
    let stdout = fixture.session(&model.address(), &[], &["go"]);
    // It was told of the line, and then replaced the file all the same.
    assert!(
        model.asked().iter().any(|it| it.body.contains("mine")),
        "{stdout}"
    );
    assert_eq!(fixture.read("a.txt"), "b\n", "{stdout}");
    let undone = |back: &[&str]| {
        fixture.session(&model.address(), &["-c"], back);
        fixture.read("a.txt")
    };
    // Undo goes back to what the user had, not past it.
    assert_eq!(undone(&["/undo"]), "a\nmine\n");
    assert_eq!(undone(&["/redo"]), "b\n");
    let (_, id) = stdout.split_once("--checkpoint ").expect(&stdout);
    let id = id.split_whitespace().next().expect("an id");
    let restore = ["session", "restore", "last", "--checkpoint", id];
    let output = fixture.saved(&restore);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fixture.read("a.txt"), "a\nmine\n");
}

#[test]
fn without_a_repository_undo_goes_back_to_what_the_user_saved_first() {
    let fixture = Fixture::without_repository();
    let edit = json!({"path": "a.txt", "old_string": "mine", "new_string": "model"});
    let steps = || {
        vec![
            Step::Call("read_file", json!({"path": "a.txt"})),
            write("a.txt", "b\n"),
            Step::Saved(
                fixture.file("a.txt"),
                "b\nmine\n",
                "edit_file",
                edit.clone(),
            ),
            Step::Done,
        ]
    };
    let model = takes(steps());
    let stdout = fixture.session(&model.address(), &[], &["go", "/undo"]);
    assert_eq!(fixture.read("a.txt"), "b\nmine\n", "{stdout}");
    assert!(
        stdout.contains("restored a.txt as it was saved outside this session; /undo again"),
        "{stdout}"
    );

    std::fs::write(fixture.file("a.txt"), "a\n").expect("file");
    let model = takes(steps());
    let stdout = fixture.session(&model.address(), &[], &["go"]);
    assert_eq!(fixture.read("a.txt"), "b\nmodel\n", "{stdout}");
    // The record outlasts the program.
    let stdout = fixture.session(&model.address(), &["-c"], &["/undo", "/undo"]);
    assert_eq!(fixture.read("a.txt"), "a\n", "{stdout}");
}

/// A turn that adds a line to `a.txt`, whatever it holds.
fn adds(line: &'static str) -> Vec<Step> {
    let edit = json!({"path": "a.txt", "old_string": "a\n", "new_string": format!("a\n{line}\n")});
    vec![Step::Call("edit_file", edit), Step::Done]
}

#[test]
fn what_the_user_did_between_two_turns_outlasts_undoing_both() {
    let fixture = Fixture::new();
    let mut steps = vec![write("x.txt", "x\n"), Step::Done];
    steps.extend(adds("model"));
    let model = takes(steps);
    let between = ["!echo mine > mine.txt", "!echo mine >> a.txt"];
    let mut lines = vec!["one", "/rewind"];
    lines.extend(between);
    lines.extend(["two", "/undo", "/undo"]);
    let stdout = fixture.session(&model.address(), &[], &lines);
    assert!(!exists(&fixture.file("x.txt")), "{stdout}");
    assert!(exists(&fixture.file("mine.txt")), "{stdout}");
    let mine = fixture.read("a.txt");
    assert!(
        mine.contains("mine") && !mine.contains("model"),
        "{mine}\n{stdout}"
    );
    assert!(!stdout.contains("as well as in it"), "{stdout}");

    // Forward again, and back at once to before the first message.
    let stdout = fixture.session(&model.address(), &["-c"], &["/redo", "/redo"]);
    assert!(exists(&fixture.file("x.txt")), "{stdout}");
    let both = fixture.read("a.txt");
    assert!(both.contains("mine") && both.contains("model"), "{both}");
    let output = fixture.saved(&["session", "restore", "last", "--turn", "1"]);
    assert!(output.status.success(), "{output:?}");
    assert!(!exists(&fixture.file("x.txt")), "{output:?}");
    assert!(exists(&fixture.file("mine.txt")), "{output:?}");
    assert_eq!(fixture.read("a.txt"), mine, "{output:?}");
}

#[test]
fn a_file_both_changed_in_turns_is_named_before_it_goes_back() {
    let fixture = Fixture::new();
    let mut steps = adds("first");
    steps.extend(adds("second"));
    let model = takes(steps);
    let lines = ["one", "/rewind", "!echo mine >> a.txt", "two", "/undo"];
    let stdout = fixture.session(&model.address(), &[], &lines);
    let theirs = fixture.read("a.txt");
    assert!(
        theirs.contains("mine") && theirs.contains("first") && !theirs.contains("second"),
        "{theirs}\n{stdout}"
    );
    let restore = ["session", "restore", "last", "--turn", "1"];
    let output = fixture.saved(&restore);
    let said = String::from_utf8_lossy(&output.stdout).into_owned();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        said.contains("as well as in it:\nM a.txt") && said.contains("--force"),
        "{said}"
    );
    assert_eq!(fixture.read("a.txt"), theirs);
    let output = fixture.saved(&[&restore[..], &["--force"]].concat());
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fixture.read("a.txt"), "a\n");
}

#[test]
fn without_a_repository_undo_asks_about_a_file_changed_since() {
    for confirmed in [false, true] {
        let fixture = Fixture::without_repository();
        let model = takes(adds("model"));
        let undo = if confirmed { "/undo confirm" } else { "/undo" };
        let lines = ["go", "!echo mine >> a.txt", undo];
        let stdout = fixture.session(&model.address(), &[], &lines);
        let named = stdout.contains("as well as in it:\nNotice: M a.txt");
        assert_eq!(named, !confirmed, "{stdout}");
        assert_eq!(fixture.read("a.txt") == "a\n", confirmed, "{stdout}");
    }
}

/// The model was told of what the user saved, and left the file alone.
#[test]
fn undo_leaves_a_file_only_the_user_saved_while_the_turn_ran() {
    let fixture = Fixture::new();
    let mut steps = replaces_a_save(&fixture);
    // It gives up after the refusal, in one of two turns.
    steps.truncate(3);
    steps.push(Step::Done);
    let refused = json!({"path": "a.txt", "content": "b\n"});
    steps.push(Step::Call("read_file", json!({"path": "a.txt"})));
    steps.push(Step::Saved(
        fixture.file("a.txt"),
        "a\nmine\nmore\n",
        "write_file",
        refused,
    ));
    steps.push(Step::Done);
    steps[0] = write("other.txt", "x\n");
    let model = takes(steps);
    let stdout = fixture.session(&model.address(), &[], &["go", "again", "/undo"]);
    assert_eq!(fixture.read("a.txt"), "a\nmine\nmore\n", "{stdout}");
    // The second turn changed nothing, so the first is the one taken back.
    assert!(stdout.contains("before \"go\""), "{stdout}");
    assert!(stdout.contains("deleted other.txt"), "{stdout}");
    assert!(!exists(&fixture.file("other.txt")), "{stdout}");
}

/// Takes the end of the last turn out of the only log, as when Rune is killed in it.
fn cut_off(fixture: &Fixture) {
    let sessions = fixture.root.path().join("state/sessions");
    let session = std::fs::read_dir(sessions).expect("sessions").next();
    let session = session.expect("a session").expect("entry").path();
    let log = session.join("events.jsonl");
    let text = std::fs::read_to_string(&log).expect("log");
    let frame = |line: &str| serde_json::from_str::<serde_json::Value>(line).expect("a frame");
    let mut frames: Vec<serde_json::Value> = text.lines().map(frame).collect();
    let last = |frame: &serde_json::Value| frame["event"]["kind"] == "tool_result";
    let at = frames.iter().rposition(last).expect("a result");
    // The model answers here within the time a snapshot takes to be noted.
    let start = |frame: &serde_json::Value| frame["event"]["boundary"] == "start";
    let late: Vec<_> = frames
        .split_off(at.saturating_add(1))
        .into_iter()
        .filter(start)
        .collect();
    frames.extend(late);
    let mut text = String::new();
    for (mut frame, seq) in frames.into_iter().zip(1_u64..) {
        frame["seq"] = seq.into();
        text.push_str(&frame.to_string());
        text.push('\n');
    }
    std::fs::write(&log, text).expect("log");
    let _ = std::fs::remove_file(session.join("session.json"));
}

fn renames(from: &str, to: &str) -> Step {
    Step::Call("rename_file", json!({"path": from, "new_path": to}))
}

#[test]
fn what_stands_in_the_place_of_a_file_is_named_before_it_goes() {
    let fixture = Fixture::new();
    std::fs::create_dir(fixture.file("lib")).expect("folder");
    std::fs::write(fixture.file("lib/x.txt"), "x\n").expect("file");
    let model = takes(vec![
        renames("a.txt", "moved.txt"),
        renames("lib/x.txt", "gone.txt"),
        Step::Done,
    ]);
    fixture.session(&model.address(), &[], &["go"]);
    let _ = std::fs::remove_dir(fixture.file("lib"));
    std::fs::write(fixture.file("lib"), "mine\n").expect("file");
    std::fs::create_dir(fixture.file("a.txt")).expect("folder");
    std::fs::write(fixture.file("a.txt/today.md"), "mine\n").expect("file");

    let stdout = fixture.session(&model.address(), &["-c"], &["/undo"]);
    for named in ["A a.txt/today.md", "A lib"] {
        assert!(stdout.contains(named), "{named}: {stdout}");
    }
    assert_eq!(fixture.read("lib"), "mine\n", "{stdout}");
    assert_eq!(fixture.read("a.txt/today.md"), "mine\n", "{stdout}");

    let stdout = fixture.session(&model.address(), &["-c"], &["/undo confirm"]);
    assert_eq!(fixture.read("a.txt"), "a\n", "{stdout}");
    assert_eq!(fixture.read("lib/x.txt"), "x\n", "{stdout}");
    let stdout = fixture.session(&model.address(), &["-c"], &["/redo"]);
    assert_eq!(fixture.read("lib"), "mine\n", "{stdout}");
    assert_eq!(fixture.read("a.txt/today.md"), "mine\n", "{stdout}");
}

#[test]
fn an_undo_that_cannot_write_a_file_changes_none() {
    let fixture = Fixture::new();
    std::fs::write(fixture.file(".gitignore"), "*.log\n").expect("file");
    let model = takes(vec![
        write("0.txt", "x\n"),
        write("z.txt", "x\n"),
        renames("a.txt", "moved.txt"),
        Step::Done,
    ]);
    fixture.session(&model.address(), &[], &["go"]);
    // No snapshot has it, so nothing but this says that the folder is in use.
    std::fs::create_dir(fixture.file("a.txt")).expect("folder");
    std::fs::write(fixture.file("a.txt/x.log"), "mine\n").expect("file");
    let stdout = fixture.session(&model.address(), &["-c"], &["/undo", "/redo"]);
    assert!(
        stdout.contains("a.txt could not be put back: there is a folder in its place"),
        "{stdout}"
    );
    assert!(stdout.contains("no file was changed"), "{stdout}");
    assert!(stdout.contains("nothing to redo"), "{stdout}");
    for name in ["0.txt", "z.txt", "moved.txt", "a.txt/x.log"] {
        assert!(exists(&fixture.file(name)), "{name}: {stdout}");
    }
    let entries = std::fs::read_dir(fixture.file(".")).expect("folder");
    let left = entries.filter(|entry| {
        let name = entry.as_ref().expect("entry").file_name();
        name.to_string_lossy().contains("rune-restore")
    });
    assert_eq!(left.count(), 0);

    std::fs::remove_dir_all(fixture.file("a.txt")).expect("remove");
    let stdout = fixture.session(&model.address(), &["-c"], &["/undo"]);
    assert_eq!(fixture.read("a.txt"), "a\n", "{stdout}");
    assert!(!exists(&fixture.file("0.txt")), "{stdout}");
}

#[test]
fn a_turn_that_was_cut_off_goes_back_once_and_comes_again() {
    let there = |fixture: &Fixture| {
        let made = ["1.txt", "2.txt", "3.txt"].iter();
        let there = made.filter(|name| exists(&fixture.file(name)));
        there.map(|name| &name[..1]).collect::<String>()
    };
    let fixture = Fixture::new();
    let steps = ["1.txt", "2.txt", "3.txt"].map(|name| [write(name, "x\n"), Step::Done]);
    let model = takes(steps.into_iter().flatten().collect());
    fixture.session(&model.address(), &[], &["one", "two", "three"]);
    cut_off(&fixture);
    let goes = |line: &str, left: &str| {
        let stdout = fixture.session(&model.address(), &["-c"], &[line]);
        assert_eq!(there(&fixture), left, "{line}: {stdout}");
        stdout
    };
    let stdout = goes("/undo", "123");
    assert!(stdout.contains("as well as in it"), "{stdout}");
    goes("/undo confirm", "1");
    goes("/undo", "");
    goes("/redo", "1");
    goes("/redo", "123");

    // The only turn.
    let fixture = Fixture::new();
    let model = takes(vec![write("1.txt", "x\n"), Step::Done]);
    fixture.session(&model.address(), &[], &["one"]);
    cut_off(&fixture);
    let lines = ["/undo", "/undo confirm", "/redo"];
    for (line, left) in lines.iter().zip(["1", "", "1"]) {
        let stdout = fixture.session(&model.address(), &["-c"], &[line]);
        assert_eq!(there(&fixture), left, "{line}: {stdout}");
    }
}

#[test]
fn what_the_user_adds_after_the_model_in_the_same_turn_is_asked_about() {
    let fixture = Fixture::new();
    let mut steps = adds("model");
    let read = json!({"path": "a.txt"});
    let saved = Step::Saved(fixture.file("a.txt"), "a\nmodel\nmine\n", "read_file", read);
    steps.insert(1, saved);
    steps.insert(0, write("other.txt", "x\n"));
    let model = takes(steps);
    let stdout = fixture.session(&model.address(), &[], &["go", "/undo"]);
    assert!(
        stdout.contains("as well as in it:\nNotice: M a.txt"),
        "{stdout}"
    );
    assert!(!stdout.contains("M other.txt") && !stdout.contains("A other.txt"));
    assert_eq!(fixture.read("a.txt"), "a\nmodel\nmine\n", "{stdout}");
    let stdout = fixture.session(&model.address(), &["-c"], &["/undo confirm", "/redo"]);
    assert_eq!(fixture.read("a.txt"), "a\nmodel\nmine\n", "{stdout}");
}

#[test]
fn a_file_named_another_way_goes_back_too() {
    let fixture = Fixture::new();
    std::fs::create_dir(fixture.file("src")).expect("folder");
    std::fs::write(fixture.file("src/b.txt"), "a\n").expect("file");
    #[cfg(unix)]
    let named = {
        std::os::unix::fs::symlink("src", fixture.file("current")).expect("link");
        "current/b.txt".to_owned()
    };
    #[cfg(not(unix))]
    let named = {
        let path = fixture.file("src").canonicalize().expect("folder");
        let path = path.to_string_lossy().to_uppercase();
        format!("{}\\b.txt", path.trim_start_matches(r"\\?\"))
    };
    let edit = json!({"path": named, "old_string": "a", "new_string": "b"});
    let model = takes(vec![
        write("other.txt", "x\n"),
        Step::Call("edit_file", edit),
        Step::Done,
    ]);
    let stdout = fixture.session(&model.address(), &[], &["go"]);
    assert_eq!(fixture.read("src/b.txt"), "b\n", "{stdout}");
    let stdout = fixture.session(&model.address(), &["-c"], &["/undo"]);
    assert_eq!(fixture.read("src/b.txt"), "a\n", "{stdout}");
    assert!(!exists(&fixture.file("other.txt")), "{stdout}");
}

#[test]
fn a_checkpoint_says_what_is_not_as_in_it() {
    let fixture = Fixture::new();
    let mut steps = vec![write("1.txt", "x\n"), Step::Done];
    steps.extend([write("2.txt", "x\n"), Step::Done]);
    let model = takes(steps);
    fixture.session(&model.address(), &[], &["one", "two"]);
    let sessions = fixture.root.path().join("state/sessions");
    let session = std::fs::read_dir(sessions).expect("sessions").next();
    let log = session
        .expect("one")
        .expect("entry")
        .path()
        .join("events.jsonl");
    let text = std::fs::read_to_string(log).expect("log");
    let mut ends = text
        .lines()
        .filter(|line| line.contains("\"boundary\":\"end\""));
    let last: serde_json::Value =
        serde_json::from_str(ends.next_back().expect("one")).expect("json");
    let commit = last["event"]["commit"].as_str().expect("commit")[..10].to_owned();
    let restore = |arguments: [&str; 2]| {
        let output = fixture.saved(&[&["session", "restore", "last"], &arguments[..]].concat());
        assert!(output.status.success(), "{output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    restore(["--turn", "1"]);
    let said = restore(["--checkpoint", &commit]);
    assert!(said.contains("not as in it"), "{said}");
    assert!(said.contains("D 1.txt"), "{said}");
}

#[test]
fn without_a_repository_undo_asks_in_a_session_opened_again() {
    let opened = |own: bool, undo: &str| {
        let fixture = Fixture::without_repository();
        let mut steps = adds("model");
        steps.insert(0, write("new.txt", "x\n"));
        let model = takes(steps);
        fixture.session(&model.address(), &[], &["go"]);
        if own {
            std::fs::write(fixture.file("a.txt"), "a day of work\n").expect("file");
        }
        let stdout = fixture.session(&model.address(), &["-c"], &[undo]);
        (
            fixture.read("a.txt"),
            exists(&fixture.file("new.txt")),
            stdout,
        )
    };
    let (text, there, stdout) = opened(true, "/undo");
    assert!(
        stdout.contains("as well as in it:\nNotice: M a.txt"),
        "{stdout}"
    );
    assert!(text == "a day of work\n" && there, "{stdout}");
    for (own, undo) in [(true, "/undo confirm"), (false, "/undo")] {
        let (text, there, stdout) = opened(own, undo);
        assert!(text == "a\n" && !there, "{stdout}");
    }
}

#[test]
fn without_a_repository_a_renamed_file_changed_since_is_asked_about() {
    let fixture = Fixture::without_repository();
    let model = takes(vec![renames("a.txt", "z.txt"), Step::Done]);
    let lines = ["go", "!echo mine >> z.txt", "/undo"];
    let stdout = fixture.session(&model.address(), &[], &lines);
    assert!(
        stdout.contains("as well as in it:\nNotice: M z.txt"),
        "{stdout}"
    );
    assert!(fixture.read("z.txt").contains("mine"), "{stdout}");
    // The record of a rename outlasts the program too.
    let stdout = fixture.session(&model.address(), &["-c"], &["/undo confirm"]);
    assert_eq!(fixture.read("a.txt"), "a\n", "{stdout}");
    assert!(!exists(&fixture.file("z.txt")), "{stdout}");
}

#[test]
fn without_a_repository_what_went_back_once_does_not_go_back_again() {
    let fixture = Fixture::without_repository();
    let read = Step::Call("read_file", json!({"path": "a.txt"}));
    let edit = json!({"path": "a.txt", "old_string": "mine", "new_string": "model"});
    let model = takes(vec![
        read,
        write("a.txt", "b\n"),
        write("new.txt", "x\n"),
        Step::Saved(fixture.file("a.txt"), "b\nmine\n", "edit_file", edit),
        Step::Done,
    ]);
    let stdout = fixture.session(&model.address(), &[], &["go", "/undo"]);
    assert_eq!(fixture.read("a.txt"), "b\nmine\n", "{stdout}");
    assert!(!exists(&fixture.file("new.txt")), "{stdout}");
    std::fs::write(fixture.file("new.txt"), "typed after the undo\n").expect("file");
    let stdout = fixture.session(&model.address(), &["-c"], &["/undo"]);
    assert_eq!(fixture.read("a.txt"), "a\n", "{stdout}");
    assert_eq!(
        fixture.read("new.txt"),
        "typed after the undo\n",
        "{stdout}"
    );
}

/// The session said that the workspace was restored, and these files kept what the model
/// had written.
#[test]
fn undo_covers_a_file_git_ignores_and_names_one_it_cannot_put_back() {
    let fixture = Fixture::new();
    let ignored = "settings.local.json\n.env.local\n";
    std::fs::write(fixture.file(".gitignore"), ignored).expect("file");
    let names = ["a.txt", "settings.local.json", ".env.local"];
    let holds = |text: &str| names.iter().all(|name| fixture.read(name) == text);
    for name in names {
        std::fs::write(fixture.file(name), "mine\n").expect("file");
    }
    let mut steps: Vec<Step> = names
        .iter()
        .map(|name| Step::Call("read_file", json!({ "path": name })))
        .collect();
    let change = json!({ "old_string": "mine", "new_string": "model" });
    for name in names {
        let mut change = change.clone();
        change["path"] = json!(name);
        steps.push(Step::Call("edit_file", change));
    }
    steps.push(Step::Done);
    let model = takes(steps);
    let stdout = fixture.session(&model.address(), &[], &["go", "/undo"]);
    assert!(holds("mine\n"), "{stdout}");
    assert!(
        stdout.contains("restored the workspace to before \"go\""),
        "{stdout}"
    );
    assert!(
        stdout.contains("restored settings.local.json +1 -1"),
        "{stdout}"
    );

    // Of what may be a secret nothing is on disk for a later run.
    let stdout = fixture.session(&model.address(), &["-c"], &["/redo", "/undo"]);
    assert_eq!(fixture.read("settings.local.json"), "mine\n", "{stdout}");
    assert!(
        stdout.contains("restored 2 of 3 files to after \"go\""),
        "{stdout}"
    );
    assert!(
        stdout.contains("not restored: .env.local (it may hold a secret"),
        "{stdout}"
    );
}

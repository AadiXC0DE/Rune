//! `rune sessions` says which session works, which waits for the user and how
//! the others ended, whichever host runs them.

#![allow(clippy::expect_used, clippy::panic)]

#[path = "support/editor.rs"]
mod editor;
mod support;
use editor::{Editor, rune};

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::{Value, json};

/// Longest a state is waited for on a slow machine.
const WAIT: Duration = Duration::from_secs(60);

/// A process that is ended with the test, however the test ends.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A turn whose answer does not come while a test runs.
fn slow() -> Turn {
    Turn {
        delay_ms: 120_000,
        ..Turn::text("too late")
    }
}

/// The settings every test starts with.
fn configured(root: &Path) {
    std::fs::write(root.join("config.toml"), "auto_upgrade = false\n").expect("config");
}

/// What `rune sessions` with `args` prints when it runs in `folder`.
fn listing(root: &Path, folder: &Path, args: &[&str]) -> String {
    let output = rune(root, "http://127.0.0.1:9")
        .current_dir(folder)
        .arg("sessions")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("the listing");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf8")
}

/// The first session listed, once it is in `state` and has said its title.
fn first_once(root: &Path, state: &str) -> Value {
    let started = Instant::now();
    loop {
        let listed: Value =
            serde_json::from_str(&listing(root, root, &["--all", "--json"])).expect("json");
        let first = listed["sessions"][0].clone();
        if first["state"] == state && first["title"] != Value::Null {
            return first;
        }
        assert!(started.elapsed() < WAIT, "never {state}: {listed}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn ask(root: &Path, provider: &ScriptedProvider, prompt: &str) -> Command {
    let mut command = rune(root, &provider.base_url());
    command
        .args(["ask", prompt])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

#[test]
fn a_run_is_working_while_it_runs_and_stopped_once_it_is_killed() {
    let dir = tempfile::tempdir().expect("temp");
    let root = dir.path();
    configured(root);
    let provider = ScriptedProvider::start(vec![slow()]);
    let mut run = Running(
        ask(root, &provider, "count the files")
            .spawn()
            .expect("run"),
    );
    let working = first_once(root, "working");
    assert_eq!(working["open_in"], "ask");
    assert_eq!(working["pid"], run.0.id());
    assert_eq!(working["title"], "count the files");
    let text = listing(root, root, &[]);
    assert!(text.contains("  working  now  count the files"), "{text}");

    run.0.kill().expect("kill");
    run.0.wait().expect("wait");
    // No waiting here: the moment the process is gone it is not working.
    let listed: Value = serde_json::from_str(&listing(root, root, &["--json"])).expect("json");
    let stopped = &listed["sessions"][0];
    assert_eq!(stopped["state"], "stopped", "{listed}");
    assert_eq!(stopped["reason"], "Rune was closed before it finished");
    assert_eq!(stopped["open_in"], Value::Null);
    assert_eq!(stopped["pid"], Value::Null);
}

#[test]
fn an_editor_waiting_for_a_yes_comes_first_with_its_question_masked() {
    let dir = tempfile::tempdir().expect("temp");
    let root = dir.path().canonicalize().expect("root");
    let (project, other) = (root.join("project"), root.join("other"));
    std::fs::create_dir_all(&project).expect("project");
    std::fs::create_dir_all(&other).expect("other");
    let provider = ScriptedProvider::start(vec![
        Turn::call(
            "c1",
            "shell",
            r#"{"action":"run","command":"deploy --with fixture-key"}"#,
        ),
        Turn::text("left it"),
        Turn::text("answered"),
    ]);
    let mut editor = Editor::start(&root, &provider, "permission_mode = 'ask'\n");
    editor.holds = true;
    editor.answer = "reject_once";
    let session = editor.open(&project);
    editor.send(
        &json!({"jsonrpc": "2.0", "id": 7, "method": "session/prompt",
        "params": {"sessionId": session, "prompt": [{"type": "text", "text": "deploy it"}]}}),
    );
    editor.wait_until_asked();

    // A run that ended later does not push it down.
    let later = ask(&root, &provider, "something else")
        .stderr(Stdio::piped())
        .output()
        .expect("run");
    let said = String::from_utf8_lossy(&later.stderr);
    assert!(later.status.success(), "{said}");
    let waiting = first_once(&root, "waiting");
    assert_eq!(waiting["id"], session);
    assert_eq!(waiting["open_in"], "editor");
    let asks = waiting["asks"].as_str().expect("a question");
    assert!(asks.starts_with("run deploy --with [redacted"), "{asks}");
    let all = listing(&root, &root, &["--all"]);
    assert!(!all.contains("fixture-key"), "{all}");
    assert!(
        all.lines()
            .nth(1)
            .is_some_and(|line| line.starts_with("    asks: run deploy")),
        "{all}"
    );
    // Someone in another folder is told as well.
    let elsewhere = listing(&root, &other, &[]);
    assert!(
        elsewhere.contains("1 session in another folder waits for you: rune sessions --all"),
        "{elsewhere}"
    );

    editor.answer_held();
    editor.answer_of(7);
    let listed: Value = serde_json::from_str(&listing(&root, &project, &["--json"])).expect("json");
    assert_eq!(listed["sessions"][0]["state"], "done", "{listed}");
    assert_eq!(listed["sessions"][0]["asks"], Value::Null);
}

#[test]
fn an_editor_that_leaves_while_it_is_asked_runs_nothing_and_leaves_a_stopped_session() {
    let dir = tempfile::tempdir().expect("temp");
    let root = dir.path().canonicalize().expect("root");
    let provider = ScriptedProvider::start(vec![
        Turn::call(
            "c1",
            "shell",
            r#"{"action":"run","command":"echo text > left.txt"}"#,
        ),
        Turn::text("must not be asked for"),
    ]);
    let mut editor = Editor::start(
        &root,
        &provider,
        "permission_mode = 'ask'
",
    );
    editor.holds = true;
    let session = editor.open(&root);
    editor.send(
        &json!({"jsonrpc": "2.0", "id": 7, "method": "session/prompt",
        "params": {"sessionId": session, "prompt": [{"type": "text", "text": "write it"}]}}),
    );
    editor.wait_until_asked();
    let waiting = first_once(&root, "waiting");
    assert_eq!(waiting["id"], session);
    // The connection is closed, and the server ends by itself.
    drop(editor);
    let listed: Value = serde_json::from_str(&listing(&root, &root, &["--json"])).expect("json");
    assert_eq!(listed["sessions"][0]["state"], "stopped", "{listed}");
    assert_eq!(listed["sessions"][0]["open_in"], Value::Null, "{listed}");
    assert!(!root.join("left.txt").exists());
    assert_eq!(provider.request_count(), 1);
}

#[test]
fn a_run_that_failed_says_why() {
    let dir = tempfile::tempdir().expect("temp");
    let root = dir.path();
    configured(root);
    let provider = ScriptedProvider::start(vec![Turn::http_error(
        404,
        r#"{"error":{"message":"no model named fixture-model"}}"#,
    )]);
    let run = ask(root, &provider, "say hello").status().expect("run");
    assert!(!run.success());
    let failed = first_once(root, "failed");
    let reason = failed["reason"].as_str().expect("a reason");
    assert!(reason.contains("no model named fixture-model"), "{reason}");
    let text = listing(root, root, &[]);
    assert!(text.contains(&format!("\n    {reason}")), "{text}");
}

#[test]
fn a_terminal_shows_when_it_waits_and_lists_the_sessions_as_text() {
    let dir = tempfile::tempdir().expect("temp");
    let root = dir.path();
    configured(root);
    let question = r#"{"questions":[{"question":"Which database?","header":"Database",
        "options":[{"label":"Postgres"},{"label":"SQLite"}]}]}"#;
    let provider = ScriptedProvider::start(vec![
        Turn::call(
            "c1",
            "shell",
            r#"{"action":"run","command":"make release"}"#,
        ),
        Turn::call("q1", "ask_user_question", question),
        Turn::text("noted"),
    ]);
    let mut session = Running(
        rune(root, &provider.base_url())
            .args(["--accessible", "--permission-mode", "ask"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("session"),
    );
    let output = BufReader::new(session.0.stdout.take().expect("stdout"));
    let printed = std::thread::spawn(move || {
        output
            .lines()
            .map_while(Result::ok)
            .collect::<Vec<_>>()
            .join("\n")
    });
    let mut input = session.0.stdin.take().expect("stdin");
    writeln!(input, "release it").expect("prompt");
    let waiting = first_once(root, "waiting");
    assert_eq!(waiting["asks"], "run make release?");
    assert_eq!(waiting["open_in"], "terminal");
    writeln!(input, "n").expect("answer");
    let started = Instant::now();
    let mut allowed = false;
    loop {
        let waiting = first_once(root, "waiting");
        if waiting["asks"] == "Which database?" {
            break;
        }
        // This mode asks before the question too.
        if waiting["asks"] == "use ask_user_question?" && !allowed {
            writeln!(input, "y").expect("answer");
            allowed = true;
        }
        assert!(started.elapsed() < WAIT, "not the question: {waiting}");
    }
    writeln!(input, "2").expect("answer");
    first_once(root, "done");
    writeln!(input, "/resume\n/quit").expect("commands");
    drop(input);
    session.0.wait().expect("exit");
    let printed = printed.join().expect("output");
    assert!(printed.contains("  done     now  release it"), "{printed}");
    assert!(!printed.contains('\u{1b}'), "{printed:?}");
}

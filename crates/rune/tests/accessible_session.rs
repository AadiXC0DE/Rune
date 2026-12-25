//! Accessible mode prints every element of a turn as plain labelled lines.

#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;
use support::terminal::Place;

use std::io::Write as _;
use std::process::{Command, Stdio};

use camino::Utf8PathBuf;
use rune_testkit::scripted::{ScriptedProvider, Turn};

#[test]
fn an_accessible_turn_prints_plan_diff_and_summary_as_plain_lines() {
    let plan = r#"{"plan":[
        {"step":"read the notes","status":"completed"},
        {"step":"fix the typo","status":"in_progress"},
        {"step":"run the tests","status":"pending"}]}"#;
    let provider = ScriptedProvider::start(vec![
        Turn::call("p1", "update_plan", plan),
        Turn::call("r1", "read_file", r#"{"path":"notes.dat"}"#),
        Turn::call("r2", "read_file", r#"{"path":"missing.txt"}"#),
        Turn::call(
            "e1",
            "edit_file",
            r#"{"path":"notes.dat","old_string":"helo","new_string":"hello"}"#,
        ),
        Turn::text("Fixed the typo."),
        // The answer to the reminder that nothing checked the change.
        Turn::text("Nothing to run here."),
    ]);
    let dir = tempfile::tempdir().expect("workspace");
    let root = Utf8PathBuf::from_path_buf(dir.path().canonicalize().expect("root")).expect("utf8");
    std::fs::write(root.join("notes.dat"), "helo world\nsecond line\n").expect("notes");
    let config = root.join("fixture.toml");
    std::fs::write(
        &config,
        format!(
            "provider = \"chat_completions\"\nbase_url = \"{}\"\nsession_titles = false\n\
             [models.chat_completions]\nid = \"fixture-model\"\n",
            provider.base_url()
        ),
    )
    .expect("config");
    let mut child = Command::new(env!("CARGO_BIN_EXE_rune"))
        .isolated_env()
        .env("HOME", &root)
        .env("RUNE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("RUNE_CONFIG", &config)
        .env("OPENAI_API_KEY", "fixture-key")
        .current_dir(&root)
        .args(["--accessible", "--permission-mode", "full-access"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("CLI");
    let mut input = child.stdin.take().expect("stdin");
    writeln!(input, "fix the typo\n/statusline\n/quit").expect("commands");
    drop(input);
    let output = child.wait_with_output().expect("output");
    let stdout = String::from_utf8(output.stdout).expect("utf8");
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!stdout.contains('\u{1b}'), "no escape bytes: {stdout:?}");
    let lines: Vec<&str> = stdout.lines().collect();
    for expected in [
        "Notice: plan 1/3: [x] read the notes; [~] fix the typo; [ ] run the tests",
        "Tool: failed read_file missing.txt - `missing.txt` does not exist",
        "Tool: - helo",
        "Tool: + hello",
        "Summary: not verified: nothing checked notes.dat after it changed",
    ] {
        assert!(
            lines.contains(&expected),
            "missing {expected:?} in {stdout}"
        );
    }
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("Tool: done read_file notes.dat")),
        "{stdout}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("Summary: 1 file +1 -1, ")),
        "{stdout}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("Notice: status line: model on, ")),
        "{stdout}"
    );
    // Key hints describe gestures line input does not have.
    assert!(!stdout.contains("ctrl-o"), "{stdout}");
    // Every line names its speaker.
    for line in &lines {
        let labelled = [
            "Notice: ",
            "Input: ",
            "User: ",
            "Tool: ",
            "Assistant: ",
            "Summary: ",
        ]
        .iter()
        .any(|label| line.starts_with(label));
        assert!(labelled, "unlabelled line {line:?} in {stdout}");
    }
}

/// A session of lines that is typed to while it runs, in a folder of its own.
struct Typed {
    child: std::process::Child,
    input: Option<std::process::ChildStdin>,
    lines: std::sync::mpsc::Receiver<String>,
    /// Everything printed so far.
    shown: String,
    root: tempfile::TempDir,
}

impl Typed {
    fn start(provider: &ScriptedProvider, arguments: &[&str]) -> Self {
        Self::start_with(provider, arguments, "")
    }

    fn start_with(provider: &ScriptedProvider, arguments: &[&str], config: &str) -> Self {
        let root = tempfile::tempdir().expect("workspace");
        let base = root.path();
        std::fs::write(base.join("fixture.toml"), config).expect("config");
        let mut child = Command::new(env!("CARGO_BIN_EXE_rune"))
            .isolated_env()
            .with_external_programs()
            .env("HOME", base)
            .env("RUNE_HOME", base.join("state"))
            .env("XDG_CONFIG_HOME", base.join("config"))
            .env("XDG_DATA_HOME", base.join("data"))
            .env("RUNE_CONFIG", base.join("fixture.toml"))
            .env("RUNE_PROVIDER", "chat_completions")
            .env("RUNE_BASE_URL", provider.base_url())
            .env("RUNE_MODEL", "fixture-model")
            .env("RUNE_API_KEY_ENV", "RUNE_FIXTURE_KEY")
            .env("RUNE_FIXTURE_KEY", "fixture-key")
            .current_dir(base)
            .args(["--accessible", "--allow-unsandboxed", "--permission-mode"])
            .args(arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("CLI");
        let output = std::io::BufReader::new(child.stdout.take().expect("stdout"));
        let (sender, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufRead::lines(output).map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            input: child.stdin.take(),
            child,
            lines,
            shown: String::new(),
            root,
        }
    }

    fn write(&mut self, text: &str) {
        let input = self.input.as_mut().expect("still open");
        input.write_all(text.as_bytes()).expect("typed");
        input.flush().expect("typed");
    }

    /// Reads on until a line that holds `text`.
    fn wait_for(&mut self, text: &str) {
        loop {
            let line = self
                .lines
                .recv_timeout(std::time::Duration::from_secs(30))
                .unwrap_or_else(|_| panic!("no {text:?} in\n{}", self.shown));
            self.shown.push_str(&line);
            self.shown.push('\n');
            if line.contains(text) {
                return;
            }
        }
    }

    /// Types the last line and waits for the end.
    fn quit(mut self) -> String {
        self.write("/quit\n");
        drop(self.input.take());
        while let Ok(line) = self.lines.recv_timeout(std::time::Duration::from_secs(30)) {
            self.shown.push_str(&line);
            self.shown.push('\n');
        }
        let status = self.child.wait().expect("ended");
        assert!(status.success(), "{}", self.shown);
        std::mem::take(&mut self.shown)
    }
}

impl Drop for Typed {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The user's messages in the last request, oldest first.
fn prompts(provider: &ScriptedProvider) -> Vec<String> {
    let requests = provider.requests();
    let body = &requests.last().expect("a request").body;
    let body: serde_json::Value = serde_json::from_str(body).expect("JSON");
    body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter(|message| message["role"] == "user")
        .filter_map(|message| message["content"].as_str())
        .map(str::to_owned)
        .collect()
}

#[test]
fn a_line_typed_before_an_approval_does_not_answer_it() {
    let provider = ScriptedProvider::start(vec![
        Turn::call(
            "run",
            "shell",
            r#"{"action":"run","command":"echo ran > ran.txt"}"#,
        ),
        Turn::text("The command was not run."),
        Turn::text("Answered."),
    ]);
    let mut session = Typed::start(&provider, &["ask"]);
    // The second line is there long before the call is asked about.
    session.write("go\nyes\n");
    session.wait_for("type y to run once");
    assert!(!session.root.path().join("ran.txt").exists());
    session.write("no\n");
    session.wait_for("The command was not run.");
    session.wait_for("Answered.");
    assert!(!session.root.path().join("ran.txt").exists());
    let shown = session.quit();
    assert_eq!(
        prompts(&provider).last().map(String::as_str),
        Some("yes"),
        "{shown}"
    );
}

#[test]
fn a_line_typed_before_a_question_does_not_answer_it() {
    let question = |text: &str| {
        serde_json::json!({
            "question": text,
            "options": [{"label": "Alpha"}, {"label": "Beta"}],
        })
    };
    let asked = serde_json::json!({"questions": [question("First?"), question("Second?")]});
    let provider = ScriptedProvider::start(vec![
        Turn::call("ask", "ask_user_question", &asked.to_string()),
        Turn::text("Noted."),
        Turn::text("Answered."),
    ]);
    let mut session = Typed::start(&provider, &["full-access"]);
    session.write("go\n1\n");
    session.wait_for("Question: First?");
    session.wait_for("Answer: enter an option number");
    session.write("2\n");
    session.wait_for("Question: Second?");
    session.wait_for("Answer: enter an option number");
    session.write("2\n");
    session.wait_for("Noted.");
    session.wait_for("Answered.");
    let shown = session.quit();
    let requests = provider.requests();
    let body: serde_json::Value = serde_json::from_str(&requests[1].body).expect("JSON");
    let messages = body["messages"].as_array().expect("messages");
    let result = messages.last().expect("the result")["content"].to_string();
    assert!(!result.contains("Alpha"), "{result}\n{shown}");
    assert_eq!(result.matches("Beta").count(), 2, "{result}\n{shown}");
    assert_eq!(prompts(&provider).last().map(String::as_str), Some("1"));
}

/// Keeps only the newest exchange, so that two are enough to compact.
const SHORT_TAIL: &str = "[limits]\ncompaction_keep_tokens = 0\n";

#[test]
fn a_compaction_stops_on_cancel_and_leaves_the_conversation() {
    let held = Turn {
        delay_ms: 120_000,
        ..Turn::text("A summary that comes too late.")
    };
    let provider = ScriptedProvider::start(vec![
        Turn::text("One."),
        Turn::text("Two."),
        held,
        Turn::text("Three."),
    ]);
    let mut session = Typed::start_with(&provider, &["full-access"], SHORT_TAIL);
    session.write("first\n");
    session.wait_for("One.");
    session.write("second\n");
    session.wait_for("Two.");
    session.write("/compact\n");
    let started = std::time::Instant::now();
    while provider.request_count() < 3 {
        assert!(started.elapsed().as_secs() < 30, "no summary was asked for");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    session.write("/cancel\n");
    session.wait_for("Notice: compaction stopped; the conversation is as it was");
    session.write("third\n");
    session.wait_for("Three.");
    session.quit();
    assert_eq!(prompts(&provider), ["first", "second", "third"]);
}

#[test]
fn a_compaction_is_held_to_the_spending_limit() {
    let provider = ScriptedProvider::start(vec![Turn::text("One."), Turn::text("Two.")]);
    let config = format!(
        "{SHORT_TAIL}[models.chat_completions]\nid = \"fixture-model\"\n\
         prices = {{ input = 10000000, output = 10000000 }}\n"
    );
    let mut session = Typed::start_with(&provider, &["full-access"], &config);
    session.write("first\n");
    session.wait_for("One.");
    session.write("second\n");
    session.wait_for("Two.");
    session.write("/budget 0.01\n/compact\n");
    session.wait_for("raise it with /budget");
    session.quit();
    assert_eq!(provider.request_count(), 2);
}

/// The conversation of an export, without its title.
fn exported(root: &std::path::Path) -> String {
    let page = std::fs::read_to_string(root.join("out.md")).expect("the export");
    let body = page.split_once('\n').expect("a title").1;
    body.replace("\r\n", "\n")
}

#[test]
fn an_export_holds_what_was_said_before_a_compaction_too() {
    let provider = ScriptedProvider::start(vec![
        Turn::text("One."),
        Turn::call("look", "read_file", r#"{"path":"notes.txt"}"#),
        Turn::text("Two."),
        Turn::text(
            "## Goal\n- SUMMARY of what the first two questions were about\n## Constraints\n- none\n\
             ## Decisions\n- none\n## State\n### Done\n- both were answered\n### In progress\n- none\n### Blocked\n- none\n## Next steps\n- none\n\
             ## Files that matter\n- none\n## Facts to keep\n- none",
        ),
        Turn::text("Three."),
        Turn::text("Four."),
    ]);
    let mut session = Typed::start_with(&provider, &["full-access"], SHORT_TAIL);
    std::fs::write(session.root.path().join("notes.txt"), "kept words\n").expect("notes");
    session.write("first question\n");
    session.wait_for("One.");
    session.write("second question\n");
    session.wait_for("Two.");
    session.write("/compact\n");
    session.wait_for("now a summary for the model");
    session.write("third question\n");
    session.wait_for("Three.");
    // The prompt this sends is Rune's, and only the command was typed.
    session.write("/init\n");
    session.wait_for("Four.");
    session.write("/export out.md\n");
    session.wait_for("wrote out.md");
    let page = exported(session.root.path());
    session.quit();
    assert_eq!(
        page,
        "\n## You\n\nfirst question\n\n## Rune\n\nOne.\n\n\
         \n## You\n\nsecond question\n\n## Rune\n\n- read_file notes.txt: notes.txt: 1 lines, 11 bytes\n\
         \n## Rune\n\nTwo.\n\n\
         \n## You\n\nthird question\n\n## Rune\n\nThree.\n\n\
         \n## You\n\n/init\n\n## Rune\n\nFour.\n\n"
    );
}

#[test]
fn an_export_without_a_compaction_reads_as_the_conversation_did() {
    let provider = ScriptedProvider::start(vec![
        Turn::call("look", "read_file", r#"{"path":"notes.txt"}"#),
        Turn::text("One."),
        Turn::text("Two."),
    ]);
    let mut session = Typed::start(&provider, &["full-access"]);
    std::fs::write(session.root.path().join("notes.txt"), "kept words\n").expect("notes");
    session.write("first question\n");
    session.wait_for("One.");
    session.write("second question\n");
    session.wait_for("Two.");
    session.write("/export out.md\n");
    session.wait_for("wrote out.md");
    let page = exported(session.root.path());
    session.quit();
    assert_eq!(
        page,
        "\n## You\n\nfirst question\n\n## Rune\n\n- read_file notes.txt: notes.txt: 1 lines, 11 bytes\n\
         \n## Rune\n\nOne.\n\n\n## You\n\nsecond question\n\n## Rune\n\nTwo.\n\n"
    );
}

#[test]
fn a_change_to_a_readme_takes_one_answer_and_no_verdict() {
    let write = |path: &str| {
        Turn::call(
            "w1",
            "write_file",
            &serde_json::json!({ "path": path, "content": "words\n" }).to_string(),
        )
    };
    for (path, requests) in [("README.md", 2), ("app.py", 3)] {
        let place = Place::new(vec![
            write(path),
            Turn::text("Done."),
            Turn::text("As said."),
        ]);
        let output = place.run(
            &["--accessible", "--permission-mode", "full-access"],
            "write it\n/quit\n",
        );
        let shown = String::from_utf8_lossy(&output.stdout).into_owned();
        assert_eq!(place.provider.request_count(), requests, "{path}: {shown}");
        let checked = path == "app.py";
        assert_eq!(
            shown.contains("Rune asked the model for one"),
            checked,
            "{shown}"
        );
        assert_eq!(shown.contains("not verified"), checked, "{shown}");
    }
}

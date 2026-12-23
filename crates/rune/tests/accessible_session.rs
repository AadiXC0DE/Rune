//! Accessible mode prints every element of a turn as plain labelled lines.

#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;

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
        Turn::call("r1", "read_file", r#"{"path":"notes.txt"}"#),
        Turn::call("r2", "read_file", r#"{"path":"missing.txt"}"#),
        Turn::call(
            "e1",
            "edit_file",
            r#"{"path":"notes.txt","old_string":"helo","new_string":"hello"}"#,
        ),
        Turn::text("Fixed the typo."),
        // The answer to the reminder that nothing checked the change.
        Turn::text("Nothing to run here."),
    ]);
    let dir = tempfile::tempdir().expect("workspace");
    let root = Utf8PathBuf::from_path_buf(dir.path().canonicalize().expect("root")).expect("utf8");
    std::fs::write(root.join("notes.txt"), "helo world\nsecond line\n").expect("notes");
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
        "Summary: not verified: nothing checked notes.txt after it changed",
    ] {
        assert!(
            lines.contains(&expected),
            "missing {expected:?} in {stdout}"
        );
    }
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("Tool: done read_file notes.txt")),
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

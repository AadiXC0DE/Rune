//! An edit that breaks a file says so in its own result, in every host, and
//! an edit that does not adds nothing.

#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::io::Write as _;
use std::process::{Command, Stdio};

use rune_testkit::scripted::{ScriptedProvider, Turn};

/// Has the model write `content` to `a.json` and returns the request that
/// follows, which holds the result of that call.
fn result_of_writing(content: &str, session: bool) -> String {
    let arguments = serde_json::json!({"path": "a.json", "content": content});
    let provider = ScriptedProvider::start(vec![
        Turn::call("w", "write_file", &arguments.to_string()),
        Turn::text("Done."),
        // The answer to the reminder that nothing checked the change.
        Turn::text("Nothing to run."),
    ]);
    let dir = tempfile::tempdir().expect("root");
    let root = dir.path();
    let work = root.join("work");
    std::fs::create_dir(&work).expect("workspace");
    let mut command = Command::new(env!("CARGO_BIN_EXE_rune"));
    command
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
        .current_dir(&work)
        .args(["--permission-mode", "full-access"])
        .args(if session {
            ["--accessible"].as_slice()
        } else {
            ["ask", "write it"].as_slice()
        })
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("CLI");
    let mut input = child.stdin.take().expect("stdin");
    if session {
        writeln!(input, "write it\n/quit").expect("lines");
    }
    drop(input);
    let output = child.wait_with_output().expect("output");
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    provider.requests()[1].body.clone()
}

#[test]
fn the_step_that_broke_a_file_says_so() {
    for session in [false, true] {
        let broken = result_of_writing("{\n  \"a\": \n}\n", session);
        assert!(
            broken.contains("`a.json` has a syntax error since this edit: line 3: expected value"),
            "{broken}"
        );
        let whole = result_of_writing("{\n  \"a\": 1\n}\n", session);
        assert!(whole.contains("Wrote `"), "{whole}");
        assert!(!whole.contains("syntax error since"), "{whole}");
    }
}

//! What people type does what they mean, and a refusal says what to do next.

#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use rune_testkit::scripted::{ScriptedProvider, Turn};

struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// A command that finds no key, no settings and no terminal.
fn rune(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rune"));
    command
        .isolated_env()
        .env("HOME", dir.join("home"))
        .env("RUNE_HOME", dir.join("state"))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("RUNE_CONFIG", dir.join("user.toml"))
        .env("RUNE_RELEASES_API", support::NO_RELEASE_LOOKUP)
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::null());
    command
}

/// The same command with a provider to talk to and a key for it.
fn connected(dir: &Path, provider: &ScriptedProvider, args: &[&str]) -> Command {
    let mut command = rune(dir, args);
    command
        .env("RUNE_PROVIDER", "chat_completions")
        .env("RUNE_BASE_URL", provider.base_url())
        .env("RUNE_MODEL", "scripted")
        .env("RUNE_API_KEY_ENV", "RUNE_FIXTURE_KEY")
        .env("RUNE_FIXTURE_KEY", "fixture-key");
    command
}

fn ran(command: &mut Command) -> Ran {
    let output = command.output().expect("run rune");
    Ran {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

#[test]
fn a_mistyped_command_is_suggested_and_sends_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = ScriptedProvider::start(vec![Turn::text("this would have cost money")]);
    for (typed, expected) in [
        (&["aks", "hi"][..], "did you mean `rune ask`?"),
        (&["sesions"], "did you mean `rune sessions`?"),
        (&["model"], "did you mean `rune models`?"),
        (&["undo"], "/undo"),
        (&["fix", "the", "bug"], "rune \"fix the bug\""),
        (&["--modle", "x", "ask", "hi"], "did you mean `--model`?"),
    ] {
        let out = ran(&mut connected(dir.path(), &provider, typed));
        assert_eq!(out.code, Some(1), "{typed:?}: {}", out.stdout);
        assert!(out.stderr.contains(expected), "{typed:?}: {}", out.stderr);
    }
    let out = ran(&mut connected(dir.path(), &provider, &["help", "aks"]));
    assert!(out.stdout.contains("`rune ask`"), "{}", out.stdout);
    assert_eq!(provider.request_count(), 0);
}

#[test]
fn one_answer_is_printed_for_p_and_for_text_without_a_terminal() {
    for args in [
        &["-p", "say hi"][..],
        &["--print", "say hi"],
        &["say hi", "-p"],
        &["say hi"],
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let provider = ScriptedProvider::start(vec![Turn::text("Hi there.")]);
        let out = ran(&mut connected(dir.path(), &provider, args));
        assert_eq!(out.code, Some(0), "{args:?}: {}", out.stderr);
        assert_eq!(out.stdout, "Hi there.\n", "{args:?}");
        assert_eq!(provider.request_count(), 1, "{args:?}");
        let body = &provider.requests()[0].body;
        assert!(body.contains("say hi"), "{args:?}: {body}");
    }
}

#[test]
fn a_session_starts_with_the_prompt_of_the_command_line() {
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = ScriptedProvider::start(vec![Turn::text("First."), Turn::text("Second.")]);
    std::fs::write(dir.path().join("user.toml"), "session_titles = false\n").expect("settings");
    // A leading `!` is text here, not a command to run.
    let mut child = connected(dir.path(), &provider, &["--accessible", "!echo one two"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("session");
    let mut input = child.stdin.take().expect("stdin");
    writeln!(input, "and then\n/exit").expect("typed");
    drop(input);
    let output = child.wait_with_output().expect("output");
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{shown}");
    assert!(shown.contains("First."), "{shown}");
    assert!(shown.contains("Second."), "{shown}");
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].body.contains("!echo one two"));
    assert!(!requests[0].body.contains("and then"));
    assert!(requests[1].body.contains("and then"));
}

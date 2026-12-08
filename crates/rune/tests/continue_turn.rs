//! A run killed mid-turn can be resumed so the same turn finishes, without
//! running again the calls that already finished.

#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use rune_core::id::SessionId;
use rune_session::SessionEvent;
use rune_testkit::scripted::{ScriptedProvider, Turn};

/// What the note of a continued turn says, whatever the stop point.
const RESUMED: &str = "and the session was resumed";

/// What an interrupted call's result starts with.
const INTERRUPTED: &str = "interrupted: the run stopped before this call's result was saved";

/// A canonical workspace inside the test's root.
fn workspace(root: &Path) -> PathBuf {
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::canonicalize(&workspace).expect("canonical workspace")
}

/// An isolated `rune` that talks to `base_url`.
fn rune(root: &Path, workspace: &Path, base_url: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rune"));
    command
        .isolated_env()
        .with_external_programs()
        .env("HOME", root.join("home"))
        .env("RUNE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("xdg-state"))
        .env("RUNE_PROVIDER", "chat_completions")
        .env("RUNE_BASE_URL", base_url)
        .env("RUNE_MODEL", "scripted")
        .env("RUNE_API_KEY_ENV", "RUNE_SCENARIO_KEY")
        .env("RUNE_SCENARIO_KEY", "scenario-key")
        .current_dir(workspace)
        .stdin(Stdio::null());
    command
}

/// Continues the session's unfinished turn headlessly.
fn continue_turn(root: &Path, workspace: &Path, base_url: &str, id: &str) -> Output {
    rune(root, workspace, base_url)
        .args(["--permission-mode", "full-access", "--allow-unsandboxed"])
        .args(["ask", "--json", "--continue-turn", id])
        .output()
        .expect("the binary to run")
}

/// The one saved session's identifier.
fn only_session(root: &Path) -> String {
    let sessions: Vec<_> = std::fs::read_dir(root.join("state").join("sessions"))
        .expect("a sessions directory")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .into_string()
                .expect("utf8")
        })
        .collect();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    sessions.into_iter().next().expect("one session")
}

/// The saved events of a session.
fn events(root: &Path, id: &str) -> Vec<SessionEvent> {
    let dir = root.join("state").join("sessions").join(id);
    let dir = camino::Utf8PathBuf::from_path_buf(dir).expect("utf8");
    rune_session::load_read_only(&dir)
        .expect("saved session")
        .events
        .into_iter()
        .map(|frame| frame.event)
        .collect()
}

/// Writes the log a killed run leaves behind into a new session.
fn killed_session(root: &Path, workspace: &Path, events: Vec<SessionEvent>) -> String {
    let utf8 = |path: PathBuf| camino::Utf8PathBuf::from_path_buf(path).expect("utf8");
    let paths = rune_core::paths::Paths {
        config_root: utf8(root.join("config")),
        state_root: utf8(root.join("state")),
        data_root: utf8(root.join("data")),
    };
    let id = SessionId::generate();
    let store = rune_session::SessionStore::create(&paths, &id).expect("session");
    store
        .append(SessionEvent::WorkspaceSet {
            workspace: workspace.to_str().expect("utf8").to_owned(),
        })
        .expect("workspace");
    for event in events {
        store.append(event).expect("event");
    }
    id.to_string()
}

/// The same command spelled for the shell this host runs commands in.
fn spelled(posix: &str, powershell: &str, cmd: &str) -> String {
    use rune_exec::ShellKind;
    match rune_exec::shell().1 {
        ShellKind::Posix | ShellKind::Bash => posix,
        ShellKind::PowerShell7 | ShellKind::WindowsPowerShell => powershell,
        ShellKind::Cmd => cmd,
    }
    .to_owned()
}

/// Lines of `file` that contain `word`; zero when it does not exist.
fn count(file: &Path, word: &str) -> usize {
    std::fs::read(file).map_or(0, |bytes| {
        // Windows PowerShell may write UTF-16, whose zero bytes are dropped.
        let text: String = String::from_utf8_lossy(&bytes).replace('\0', "");
        text.lines().filter(|line| line.contains(word)).count()
    })
}

/// Waits for `path` to exist, or panics with what the child printed.
fn wait_for(path: &Path, child: &mut Child) {
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(60))
        .expect("deadline");
    while !path.exists() {
        if let Ok(Some(status)) = child.try_wait() {
            let mut stderr = String::new();
            if let Some(mut pipe) = child.stderr.take() {
                let _ = std::io::Read::read_to_string(&mut pipe, &mut stderr);
            }
            panic!(
                "the run ended with {status} before {} existed: {stderr}",
                path.display()
            );
        }
        assert!(
            Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_run_killed_mid_tool_continues_without_running_finished_calls_again() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let workspace = workspace(root);
    let append = spelled(
        "echo ran >> count.txt",
        "Add-Content -Path count.txt -Value ran",
        "echo ran>>count.txt",
    );
    let block = spelled(
        "echo started >> started.txt; sleep 30",
        "Add-Content -Path started.txt -Value started; Start-Sleep -Seconds 30",
        "echo started>>started.txt & ping -n 60 127.0.0.1 >nul",
    );
    let shell =
        |command: &str| serde_json::json!({"action": "run", "command": command}).to_string();
    let first = ScriptedProvider::start(vec![
        Turn::call("call_1", "shell", &shell(&append)),
        Turn::call("call_2", "shell", &shell(&block)),
    ]);
    let mut child = rune(root, &workspace, &first.base_url())
        .args(["--permission-mode", "full-access", "--allow-unsandboxed"])
        .args(["ask", "--json", "--", "count, then wait"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the binary to run");
    // The second call is running: the first finished and its step was saved.
    wait_for(&workspace.join("started.txt"), &mut child);
    child.kill().expect("kill the run");
    child.wait().expect("reap the run");
    assert_eq!(count(&workspace.join("count.txt"), "ran"), 1);

    let id = only_session(root);
    let second = ScriptedProvider::start(vec![Turn::text("Finished after the interruption.")]);
    let output = continue_turn(root, &workspace, &second.base_url(), &id);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr:\n{stderr}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON result");
    assert_eq!(result["final_output"], "Finished after the interruption.");
    assert_eq!(result["session_id"], id.as_str());

    // One request, carrying the finished call's result, the interrupted
    // call's result and the note naming the stop point.
    let requests = second.requests();
    assert_eq!(requests.len(), 1);
    let body = &requests[0].body;
    assert!(body.contains("\"tool_call_id\":\"call_1\""), "{body}");
    assert!(body.contains("\"tool_call_id\":\"call_2\""), "{body}");
    assert_eq!(body.matches(INTERRUPTED).count(), 1, "{body}");
    assert!(body.contains("while tool calls were running"), "{body}");
    assert_eq!(body.matches(RESUMED).count(), 1, "{body}");
    let request: serde_json::Value = serde_json::from_str(body).expect("request JSON");
    let last = request["messages"]
        .as_array()
        .expect("messages")
        .last()
        .expect("last message");
    assert_eq!(last["role"], "user");
    assert!(last["content"].to_string().contains(RESUMED), "{last}");

    // Neither call ran again.
    assert_eq!(count(&workspace.join("count.txt"), "ran"), 1);
    assert_eq!(count(&workspace.join("started.txt"), "started"), 1);

    // The continued turn is saved as finished, so there is nothing left to
    // continue.
    let saved = events(root, &id);
    assert!(
        saved.contains(&SessionEvent::TurnFinished { turn: 2 }),
        "{saved:?}"
    );
    let again = continue_turn(root, &workspace, &second.base_url(), &id);
    assert!(!again.status.success());
    let stderr = String::from_utf8_lossy(&again.stderr);
    assert!(
        stderr.contains(&format!(
            "session `{id}` has no unfinished turn to continue: its last turn finished"
        )),
        "{stderr}"
    );
    assert_eq!(second.requests().len(), 1, "no request for a finished turn");
}

#[test]
fn a_partial_answer_is_continued_once_and_not_duplicated() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let workspace = workspace(root);
    let id = killed_session(
        root,
        &workspace,
        vec![
            SessionEvent::UserMessage {
                text: "write two lines".to_owned(),
            },
            SessionEvent::TurnStarted { turn: 1 },
            SessionEvent::AssistantDelta {
                turn: 1,
                text: "FIRST-LINE-OF-THE-ANSWER\n".to_owned(),
            },
        ],
    );
    let provider = ScriptedProvider::start(vec![Turn::text("SECOND-LINE")]);
    let output = continue_turn(root, &workspace, &provider.base_url(), &id);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr:\n{stderr}");

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let request: serde_json::Value = serde_json::from_str(&requests[0].body).expect("request JSON");
    let roles: Vec<&str> = request["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter_map(|message| message["role"].as_str())
        .filter(|role| *role != "system")
        .collect();
    assert_eq!(roles, ["user", "assistant", "user"], "{request}");
    let body = &requests[0].body;
    assert_eq!(
        body.matches("FIRST-LINE-OF-THE-ANSWER").count(),
        1,
        "{body}"
    );
    assert!(
        body.contains("while the response above was streaming"),
        "{body}"
    );

    // Replayed, the partial answer is one message and the continuation another.
    let saved = events(root, &id);
    let frames: Vec<_> = saved
        .iter()
        .enumerate()
        .map(|(index, event)| {
            rune_session::EventFrame::new(
                rune_core::id::EventSeq(u64::try_from(index).expect("index") + 1),
                0,
                event.clone(),
            )
        })
        .collect();
    let answers: Vec<String> = rune_session::replay::replay_events(&frames)
        .filter_map(|frame| match &frame.event {
            SessionEvent::AssistantMessage { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(answers, ["FIRST-LINE-OF-THE-ANSWER\n", "SECOND-LINE"]);
}

#[test]
fn a_finished_session_is_a_usage_error_naming_why() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let workspace = workspace(root);
    let provider = ScriptedProvider::start(vec![Turn::text("All done.")]);
    let output = rune(root, &workspace, &provider.base_url())
        .args(["ask", "--json", "--", "say done"])
        .output()
        .expect("the binary to run");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let id = only_session(root);
    assert!(events(root, &id).contains(&SessionEvent::TurnFinished { turn: 1 }));

    let again = continue_turn(root, &workspace, &provider.base_url(), &id);
    assert!(!again.status.success());
    let stderr = String::from_utf8_lossy(&again.stderr);
    assert!(
        stderr.contains("has no unfinished turn to continue: its last turn finished"),
        "{stderr}"
    );
    assert!(stderr.contains("rune resume"), "{stderr}");
    assert_eq!(provider.requests().len(), 1);

    // A prompt beside the flag is refused before anything is read.
    let with_prompt = rune(root, &workspace, &provider.base_url())
        .args(["ask", "--continue-turn", &id, "--", "and more"])
        .output()
        .expect("the binary to run");
    assert!(!with_prompt.status.success());
    assert!(
        String::from_utf8_lossy(&with_prompt.stderr).contains("takes no prompt"),
        "{with_prompt:?}"
    );
}

#[test]
fn an_accessible_resume_offers_the_unfinished_turn_and_enter_continues_it() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let workspace = workspace(root);
    std::fs::write(workspace.join("notes.txt"), "NOTES-CONTENT\n").expect("notes");
    let id = killed_session(
        root,
        &workspace,
        vec![
            SessionEvent::UserMessage {
                text: "read the notes".to_owned(),
            },
            SessionEvent::TurnStarted { turn: 1 },
            SessionEvent::ToolCall {
                call_id: "call_1".to_owned(),
                name: "read_file".to_owned(),
                arguments: r#"{"path":"notes.txt"}"#.to_owned(),
            },
            SessionEvent::ToolResult {
                call_id: "call_1".to_owned(),
                ok: true,
                output: "NOTES-CONTENT".to_owned(),
            },
        ],
    );
    // No title request competes with the turn's.
    let config = root.join("config").join("rune");
    std::fs::create_dir_all(&config).expect("config directory");
    std::fs::write(
        config.join("config.toml"),
        "session_titles = false
",
    )
    .expect("config");
    let provider = ScriptedProvider::start(vec![Turn::text("The notes say NOTES-CONTENT.")]);
    let mut child = rune(root, &workspace, &provider.base_url())
        .args([
            "--accessible",
            "--permission-mode",
            "full-access",
            "resume",
            &id,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the binary to run");
    let mut input = child.stdin.take().expect("stdin");
    // An empty line is Enter on an empty draft.
    writeln!(input, "\n/quit").expect("input");
    drop(input);
    let output = child.wait_with_output().expect("output");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines: Vec<&str> = stdout.lines().collect();
    for expected in [
        "Notice: the last turn stopped before it finished (between steps); press Enter to continue it, or type a new message",
        "Notice: continuing the turn that stopped",
    ] {
        assert!(
            lines.contains(&expected),
            "missing {expected:?} in {stdout}"
        );
    }
    assert!(stdout.contains("The notes say NOTES-CONTENT."), "{stdout}");

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let body = &requests[0].body;
    assert!(
        body.contains("before its next response was saved"),
        "{body}"
    );
    assert_eq!(body.matches(RESUMED).count(), 1, "{body}");
    let saved = events(root, &id);
    assert!(
        saved.contains(&SessionEvent::TurnFinished { turn: 2 }),
        "{saved:?}"
    );
    // The read was not run again: the only result is the saved one.
    let results = saved
        .iter()
        .filter(|event| matches!(event, SessionEvent::ToolResult { .. }))
        .count();
    assert_eq!(results, 1, "{saved:?}");
}

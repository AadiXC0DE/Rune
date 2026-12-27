//! What is left when a provider, the clock or the machine misbehaves.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod support;
use support::CommandExt as _;

use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use rune_session::HOLDER_FILE;
use rune_testkit::routes::{Reply, RouteServer};
use serde_json::{Value, json};

struct Home {
    root: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("home");
        let work = root.path().join("work");
        std::fs::create_dir(&work).expect("project");
        std::fs::write(work.join("a.txt"), "a\n").expect("file");
        let mut git = Command::new("git");
        let made = git.args(["init", "-q"]).current_dir(&work).status();
        assert!(made.expect("git").success());
        Self { root }
    }

    fn command(&self, server: &RouteServer, arguments: &[&str]) -> Command {
        let root = self.root.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_rune"));
        command
            .isolated_env()
            .with_external_programs()
            .env("HOME", root)
            .env("RUNE_HOME", root.join("state"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("RUNE_PROVIDER", "chat_completions")
            .env("RUNE_BASE_URL", server.address())
            .env("RUNE_MODEL", "fixture-model")
            .env("OPENAI_API_KEY", "fixture-key")
            .env("RUNE_ALLOW_UNSANDBOXED", "1")
            .current_dir(root.join("work"))
            .args(["--permission-mode", "full-access"])
            .args(arguments);
        command
    }

    fn run(&self, server: &RouteServer, arguments: &[&str]) -> Output {
        let mut command = self.command(server, arguments);
        command.stdin(Stdio::null()).output().expect("CLI")
    }

    /// A session of plain lines, and what it printed.
    fn session(&self, server: &RouteServer, arguments: &[&str], lines: &[&str]) -> String {
        let mut child = self
            .command(server, &[&["--accessible"], arguments].concat())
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
        assert!(output.status.success(), "{stdout}\n{output:?}");
        stdout
    }

    fn file(&self, name: &str) -> PathBuf {
        self.root.path().join("work").join(name)
    }

    /// The folder of the only session.
    fn stored(&self) -> PathBuf {
        let mut found = std::fs::read_dir(self.root.path().join("state/sessions"))
            .expect("sessions")
            .map(|entry| entry.expect("entry").path());
        found.next().expect("a session")
    }

    /// Changes the log of a session frame by frame; `None` leaves one out.
    fn rewrite(&self, change: impl Fn(Value) -> Option<Value>) {
        let session = self.stored();
        let log = session.join("events.jsonl");
        let text = std::fs::read_to_string(&log).expect("log");
        let frames = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("frame"));
        let mut text = String::new();
        for (mut frame, seq) in frames.filter_map(change).zip(1_u64..) {
            frame["seq"] = seq.into();
            text.push_str(&frame.to_string());
            text.push('\n');
        }
        std::fs::write(&log, text).expect("log");
        let _ = std::fs::remove_file(session.join("session.json"));
    }
}

/// An answer with these calls, each an identifier with a file to make.
fn makes(calls: &[(&str, &str)]) -> Reply {
    let calls: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(index, (id, path))| {
            let arguments = json!({"path": path, "content": "x\n"}).to_string();
            json!({"index": index, "id": id, "type": "function",
                   "function": {"name": "write_file", "arguments": arguments}})
        })
        .collect();
    Reply::events(&[
        json!({"choices":[{"index":0,"delta":{"tool_calls": calls}}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
    ])
}

/// A model that makes the files, as often as it is asked something new.
fn maker(calls: &'static [(&'static str, &'static str)]) -> RouteServer {
    RouteServer::start(move |asked| {
        if !asked.path.contains("/chat") {
            return Reply::missing();
        }
        let messages = asked.json()["messages"].clone();
        let last = messages.as_array().and_then(|all| all.last()).cloned();
        if last.is_some_and(|last| last["role"] == "tool") {
            Reply::chat(&["Done."], &json!({}))
        } else {
            makes(calls)
        }
    })
}

/// Both ran, and then every further request of the session was refused.
#[test]
fn two_calls_under_one_identifier_do_not_end_a_session() {
    let home = Home::new();
    let server = maker(&[("same", "one.txt"), ("same", "two.txt")]);
    let output = home.run(&server, &["ask", "go"]);
    assert!(output.status.success(), "{output:?}");
    assert!(home.file("one.txt").exists() && home.file("two.txt").exists());
    let sent = |at: usize| server.asked()[at].json()["messages"].clone();
    let answered = |messages: &Value| -> Vec<String> {
        let all = messages.as_array().expect("messages").iter();
        let results = all.filter(|message| message["role"] == "tool");
        results
            .map(|result| result["tool_call_id"].as_str().expect("id").to_owned())
            .collect()
    };
    assert_eq!(answered(&sent(1)), ["same", "same-2"]);

    // One saved before they were told apart lives again.
    home.rewrite(|frame| {
        let text = frame.to_string().replace("same-2", "same");
        Some(serde_json::from_str(&text).expect("frame"))
    });
    let output = home.run(&server, &["ask", "--continue", "more"]);
    assert!(output.status.success(), "{output:?}");
    let asked = server.asked().len();
    let last = sent(asked - 1);
    assert_eq!(answered(&last)[..2], ["same", "same-2"], "{last}");
    assert!(!last.to_string().contains("interrupted"), "{last}");
}

/// Flask, for one, calls a stream that, when nothing else is said.
#[test]
fn a_stream_that_is_called_a_page_is_read() {
    let home = Home::new();
    let server = RouteServer::start(|_| {
        Reply::chat(&["Hello."], &json!({})).with_header("content-type", "text/html; charset=utf-8")
    });
    let output = home.run(&server, &["ask", "hi"]);
    let said = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success() && said.contains("Hello."),
        "{output:?}"
    );
}

#[test]
fn a_web_page_in_place_of_an_answer_is_named_at_once() {
    let home = Home::new();
    let page = "<html><head><TITLE>\n Sign in to\n the wifi </TITLE></head></html>";
    let server = RouteServer::start(move |_| Reply::page(page));
    let output = home.run(&server, &["ask", "hi"]);
    assert!(!output.status.success());
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        said.contains("answered with a web page, \"Sign in to the wifi\""),
        "{said}"
    );
    let asked = server.asked();
    let chats = asked.iter().filter(|asked| asked.path.contains("/chat"));
    assert_eq!(chats.count(), 1);
}

/// A session of a day when the clock was a year ahead is not the last one for a year.
#[test]
fn a_session_dated_in_the_future_is_not_the_last_one() {
    let home = Home::new();
    let server = RouteServer::start(|_| Reply::chat(&["Said."], &json!({})));
    home.run(&server, &["ask", "WRONG year"]);
    let year = 365_u64 * 24 * 60 * 60 * 1_000;
    home.rewrite(|mut frame| {
        let at = frame["timestamp_ms"].as_u64().expect("time");
        frame["timestamp_ms"] = at.saturating_add(year).into();
        Some(frame)
    });
    home.run(&server, &["ask", "RIGHT year"]);
    let output = home.run(&server, &["ask", "--continue", "go on"]);
    assert!(output.status.success(), "{output:?}");
    let last = server.asked().last().expect("asked").body.clone();
    assert!(
        last.contains("RIGHT year") && !last.contains("WRONG"),
        "{last}"
    );
}

/// Rune was killed before the first checkpoint was there.
#[test]
fn a_change_before_the_first_checkpoint_is_not_denied() {
    let home = Home::new();
    let server = maker(&[("c", "made.txt")]);
    home.session(&server, &[], &["go"]);
    home.rewrite(|frame| {
        let kind = frame["event"]["kind"].as_str().unwrap_or_default();
        let kept = !matches!(kind, "workspace_checkpoint" | "turn_finished");
        kept.then_some(frame)
    });
    let honest = "what turn 1 changed cannot be taken back: no checkpoint is from before it";
    let shown = home.session(&server, &["-c"], &["/undo"]);
    assert!(shown.contains(honest), "{shown}");
    // Nor in a run that took none.
    let home = Home::new();
    home.run(&server, &["ask", "go"]);
    let shown = home.session(&server, &["-c"], &["/undo"]);
    assert!(shown.contains(honest), "{shown}");
}

/// Rune was killed when one of two files had gone back.
#[test]
fn a_step_back_that_was_cut_off_can_be_finished_or_taken_forward_whole() {
    for next in ["/redo", "/undo"] {
        cut_off_and_then(next);
    }
}

fn cut_off_and_then(next: &str) {
    let home = Home::new();
    let server = maker(&[("c", "one.txt"), ("d", "two.txt")]);
    home.session(&server, &[], &["go"]);
    let log = home.stored().join("events.jsonl");
    let before = std::fs::read_to_string(&log).expect("log");
    let shown = home.session(&server, &["-c"], &["/undo"]);
    assert!(!home.file("one.txt").exists(), "{shown}");
    let after = std::fs::read_to_string(&log).expect("log");
    let restored: Value = after
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("frame"))
        .find(|frame| frame["event"]["kind"] == "restored")
        .expect("a restore");
    std::fs::write(&log, before).expect("log");
    let _ = std::fs::remove_file(home.stored().join("session.json"));
    std::fs::write(home.file("two.txt"), "x\n").expect("file");
    let stores = std::fs::read_dir(home.root.path().join("state/checkpoints")).expect("stores");
    let mut stores = stores.map(|entry| entry.expect("entry").path());
    let store = stores.find(|path| path.is_dir()).expect("a store");
    let id = home.stored().file_name().expect("id").to_owned();
    let note = store.join(format!("rune-restoring-{}", id.to_string_lossy()));
    // Only a private file is taken for one of Rune's own.
    let place = camino::Utf8Path::from_path(&note).expect("text");
    rune_core::paths::write_private(place, &restored["event"].to_string()).expect("note");

    let shown = home.session(&server, &["-c"], &[next]);
    assert!(shown.contains("the last step back was cut off"), "{shown}");
    let there = next == "/redo";
    let both = |there: bool, shown: &str| {
        let is = ["one.txt", "two.txt"].map(|name| home.file(name).exists());
        assert_eq!(is, [there, there], "{shown}");
    };
    both(there, &shown);
    assert!(!note.exists());
    // Nothing is left of it, and the way to the other side is open.
    let back = if there { "/undo" } else { "/redo" };
    let shown = home.session(&server, &["-c"], &[back]);
    assert!(!shown.contains("cut off"), "{shown}");
    both(!there, &shown);
}

/// What a long turn spent is in the ledger before it ends, should it never do so.
#[test]
fn a_long_turn_is_written_down_on_the_way() {
    for arguments in [&["ask", "go"][..], &["--accessible"]] {
        let home = Home::new();
        let ledger = home.root.path().join("state/usage.jsonl");
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = {
            let (ledger, seen) = (ledger.clone(), std::sync::Arc::clone(&seen));
            let asked_so_far = std::sync::atomic::AtomicUsize::new(0);
            RouteServer::start(move |asked| {
                if !asked.path.contains("/chat") {
                    return Reply::missing();
                }
                let at = asked_so_far.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let text = std::fs::read_to_string(&ledger).unwrap_or_default();
                seen.lock().expect("seen").push(text.lines().count());
                if at < 11 {
                    makes(&[("c", "made.txt")])
                } else {
                    Reply::chat(&["Done."], &json!({}))
                }
            })
        };
        if arguments[0] == "ask" {
            home.run(&server, arguments);
        } else {
            let shown = home.session(&server, &[], &["go", "/cost"]);
            assert!(shown.contains("(1 turn, 1"), "{shown}");
        }
        let seen = seen.lock().expect("seen").clone();
        assert_eq!((seen[9], seen[10]), (0, 1), "{seen:?}");
        let text = std::fs::read_to_string(&ledger).expect("ledger");
        let counts = text.lines().map(|line| {
            let line: Value = serde_json::from_str(line).expect("record");
            line["request_count"].as_u64().expect("count")
        });
        assert_eq!(counts.sum::<u64>(), seen.len() as u64);
    }
}

/// Rune was killed while it wrote a file.
#[test]
fn what_was_half_written_is_removed_when_the_session_goes_on() {
    let home = Home::new();
    let server = maker(&[("c", "made.txt")]);
    home.session(&server, &[], &["go"]);
    let session = home.stored();
    home.rewrite(|frame| {
        let kind = frame["event"]["kind"].as_str().unwrap_or_default();
        let kept = matches!(
            kind,
            "workspace_set" | "model_set" | "user_message" | "turn_started" | "assistant_content"
        );
        (kept || kind == "tool_call").then_some(frame)
    });
    // The record of a process that is gone.
    let mut gone = Command::new(env!("CARGO_BIN_EXE_rune"));
    let mut gone = gone
        .arg("--version")
        .stdout(Stdio::null())
        .spawn()
        .expect("CLI");
    let pid = gone.id();
    gone.wait().expect("ended");
    let holder = json!({"pid": pid, "since_ms": 1}).to_string();
    std::fs::write(session.join(HOLDER_FILE), holder).expect("holder");
    let staged = home.file(&format!(".rune-stage-{pid:x}-18f476739302f320-0"));
    std::fs::write(&staged, "half").expect("staged");
    let shown = home.session(&server, &["-c"], &["/cost"]);
    assert!(shown.contains("no longer running"), "{shown}");
    assert!(!staged.exists(), "{shown}");
}

/// The provider has cached what it was sent, and what it signed stands for it. A call Rune
/// repaired was sent as it ran, and came back as the model had written it.
#[test]
fn a_session_goes_on_with_what_the_provider_was_sent() {
    let home = Home::new();
    let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = std::sync::Arc::clone(&sent);
    let server = RouteServer::start(move |asked| {
        if !asked.path.contains("/chat") {
            return Reply::missing();
        }
        let mut seen = seen.lock().expect("requests");
        seen.push(asked.json()["messages"].clone());
        if seen.len() > 1 {
            return Reply::chat(&["Done."], &json!({}));
        }
        let edits = json!([{"old_string": "a", "new_string": "b"}]).to_string();
        let calls = [
            ("edit_file", json!({"path": "a.txt", "edits": edits})),
            ("Read", json!({"file_path": "a.txt"})),
        ];
        let calls: Vec<Value> = calls
            .iter()
            .enumerate()
            .map(|(index, (name, arguments))| {
                json!({"index": index, "id": format!("c{index}"), "type": "function",
                       "function": {"name": name, "arguments": arguments.to_string()}})
            })
            .collect();
        Reply::events(&[
            json!({"choices":[{"index":0,"delta":{"tool_calls": calls}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ])
    });
    assert!(home.run(&server, &["ask", "go"]).status.success());
    // As if it had been killed before the turn ended, too.
    for ended in [true, false] {
        if !ended {
            home.rewrite(|frame| {
                let kind = frame["event"]["kind"].as_str().unwrap_or_default();
                (kind != "turn_finished").then_some(frame)
            });
        }
        let asked = home.run(&server, &["ask", "--continue", "and now?"]);
        assert!(asked.status.success(), "{asked:?}");
        let sent = sent.lock().expect("requests");
        let [.., before, after] = sent.as_slice() else {
            panic!("{sent:?}");
        };
        let before = before.as_array().expect("messages");
        let after = after.as_array().expect("messages");
        assert_eq!(after[..before.len()], before[..]);
        let called = |message: &Value| message["tool_calls"][1]["function"]["name"] == "read_file";
        assert!(before.iter().any(called), "{before:?}");
    }
}

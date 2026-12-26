//! `rune ask --background` starts a run that needs no terminal, and
//! `rune sessions stop` ends one with everything it started.

#![allow(clippy::expect_used, clippy::panic)]

#[path = "support/editor.rs"]
mod editor;
mod support;
use editor::rune;

use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rune_testkit::routes::{Reply, RouteServer};
use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::{Value, json};

/// Longest something is waited for on a slow machine.
const WAIT: Duration = Duration::from_secs(60);

/// A provider that answers once the test says so.
struct Held {
    server: RouteServer,
    answers: Arc<(Mutex<bool>, Condvar)>,
}

impl Held {
    fn start() -> Self {
        let answers = Arc::new((Mutex::new(false), Condvar::new()));
        let gate = Arc::clone(&answers);
        let server = RouteServer::start(move |asked| {
            if !asked.line().contains("/chat/completions") {
                return Reply::missing();
            }
            let open = gate.0.lock().expect("gate");
            drop(gate.1.wait_while(open, |open| !*open).expect("gate"));
            Reply::chat(
                &["Still here."],
                &json!({"prompt_tokens": 9, "completion_tokens": 3}),
            )
        });
        Self { server, answers }
    }

    fn release(&self) {
        *self.answers.0.lock().expect("gate") = true;
        self.answers.1.notify_all();
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.release();
    }
}

/// A home of its own. Every run still going when the test ends is ended with it.
struct Home {
    dir: tempfile::TempDir,
    provider: ScriptedProvider,
    base_url: String,
}

impl Home {
    fn new(config: &str, turns: Vec<Turn>) -> Self {
        let dir = tempfile::tempdir().expect("temp");
        std::fs::write(
            dir.path().join("config.toml"),
            format!("auto_upgrade = false\n{config}"),
        )
        .expect("config");
        let provider = ScriptedProvider::start(turns);
        let base_url = provider.base_url();
        Self {
            dir,
            provider,
            base_url,
        }
    }

    /// A home whose provider is `held`.
    fn over(held: &Held) -> Self {
        let mut home = Self::new("", Vec::new());
        home.base_url = format!("{}/v1", held.server.address());
        home
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = rune(self.root(), &self.base_url);
        command.args(args).stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("rune")
    }

    fn sessions(&self) -> Vec<Value> {
        let output = self.run(&["sessions", "--json"]);
        let listed: Value = serde_json::from_slice(&output.stdout).expect("json");
        listed["sessions"].as_array().expect("sessions").clone()
    }

    /// Starts a run in the background and returns its session's id.
    fn start(&self, args: &[&str]) -> String {
        let run = self
            .command(&[&["ask", "--background", "--json"], args].concat())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("rune");
        // Read to the end, as a script does. That must not wait for the run.
        let (sender, output) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(run.wait_with_output()));
        let output = output
            .recv_timeout(WAIT)
            .expect("the run holds the output of the command that started it")
            .expect("output");
        assert!(output.status.success(), "{}", stderr(&output));
        let started: Value = serde_json::from_slice(&output.stdout).expect("json");
        started["session_id"].as_str().expect("an id").to_owned()
    }

    /// The session, once it is in `state`.
    fn once(&self, id: &str, state: &str) -> Value {
        let started = Instant::now();
        loop {
            let sessions = self.sessions();
            let found = sessions.iter().find(|session| session["id"] == id);
            if let Some(session) = found.filter(|session| session["state"] == state) {
                return session.clone();
            }
            // How a turn ended, and what the run printed, say what went wrong.
            let log = || {
                let dir = self.root().join("state/sessions").join(id);
                ["events.jsonl", "background.log"]
                    .map(|name| std::fs::read_to_string(dir.join(name)).unwrap_or_default())
            };
            assert!(
                started.elapsed() < WAIT,
                "never {state}: {sessions:?}
{:#?}",
                log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let output = self.run(&["sessions", "--json"]);
        let listed: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
        for session in listed["sessions"].as_array().into_iter().flatten() {
            if let Some(pid) = session["pid"].as_u64() {
                end(pid);
            }
        }
    }
}

/// Ends a process this test started, and what it started.
fn end(pid: u64) {
    let pid = pid.to_string();
    let mut command = if cfg!(windows) {
        let mut command = Command::new("taskkill");
        command.args(["/F", "/T", "/PID", &pid]);
        command
    } else {
        let mut command = Command::new("kill");
        command.args(["-9", &pid]);
        command
    };
    let _ = command.stdout(Stdio::null()).stderr(Stdio::null()).status();
}

/// Whether a process with `mark` in its command line is there.
///
/// Looked for by its command line, since a sandbox gives a command another
/// process id than the one it has outside.
fn is_there(mark: &str) -> bool {
    let output = if cfg!(windows) {
        // The mark is split, so this command does not find itself.
        let (head, tail) = mark.split_at(4);
        let query = format!(
            "@(Get-CimInstance Win32_Process | Where-Object {{ $_.CommandLine -like              ('*' + '{head}' + '{tail}' + '*') }}).Count"
        );
        Command::new("powershell")
            .args(["-NoProfile", "-Command", &query])
            .output()
            .expect("powershell")
    } else {
        Command::new("pgrep")
            .args(["-f", mark])
            .output()
            .expect("pgrep")
    };
    !matches!(stdout(&output).trim(), "" | "0")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The same command spelled for the shell this host runs commands in.
fn spelled(posix: &str, powershell: &str) -> String {
    match rune_exec::shell().1 {
        rune_exec::ShellKind::Posix | rune_exec::ShellKind::Bash => posix,
        _ => powershell,
    }
    .to_owned()
}

#[test]
fn a_background_run_goes_on_by_itself() {
    let held = Held::start();
    let home = Home::over(&held);
    let id = home.start(&["take your time"]);
    let working = home.once(&id, "working");
    assert_eq!(working["title"], "take your time");
    assert_eq!(working["open_in"], "ask");
    held.release();
    // Its turn is over a moment before its process is.
    let asked = Instant::now();
    while home.once(&id, "done")["pid"] != Value::Null {
        assert!(asked.elapsed() < WAIT, "the run did not end");
        std::thread::sleep(Duration::from_millis(50));
    }
    let said = home.run(&["session", "output", &id]);
    assert_eq!(stdout(&said).trim(), "Still here.");
}

#[test]
fn a_background_run_may_do_what_a_foreground_run_may_and_opens_afterwards() {
    let call = || Turn::call("w1", "shell", r#"{"action":"run","command":"mkdir made"}"#);
    let home = Home::new(
        "permission_mode = 'ask'\n",
        vec![
            call(),
            Turn::text("It is not allowed here."),
            call(),
            Turn::text("It is not allowed here."),
            Turn {
                match_text: Some("go on with it".to_owned()),
                ..Turn::text("Going on.")
            },
        ],
    );
    let foreground = home.run(&["ask", "make a folder"]);
    assert!(foreground.status.success(), "{}", stderr(&foreground));
    let id = home.start(&["make a folder"]);
    home.once(&id, "done");
    let said = home.run(&["session", "output", &id]);
    let said = stdout(&said);
    assert!(said.starts_with("It is not allowed here."), "{said}");
    // What needs a yes is refused, and all else is as in the foreground too:
    // the same requests, byte for byte.
    assert!(!home.root().join("made").exists());
    let requests = home.provider.requests();
    assert_eq!(requests.len(), 4);
    for (foreground, background) in requests[..2].iter().zip(&requests[2..]) {
        assert_eq!(foreground.body, background.body);
    }

    let more = home.run(&["ask", "--resume", &id, "go on with it"]);
    assert_eq!(stdout(&more).trim(), "Going on.", "{}", stderr(&more));
    assert_eq!(home.sessions().len(), 2);
}

#[test]
fn stopping_a_run_ends_the_commands_it_started() {
    // Part of the command itself, so it is in the command line of its shell.
    let mark = format!("mark{}", std::process::id());
    let command = spelled(
        &format!("echo {mark} > running.txt; sleep 120; echo {mark}"),
        &format!("Set-Content running.txt {mark}; Start-Sleep 120; echo {mark}"),
    );
    let arguments = serde_json::json!({ "action": "run", "command": command }).to_string();
    let home = Home::new(
        "permission_mode = 'full-access'\n",
        vec![
            Turn::call("c1", "shell", &arguments),
            Turn::text("not reached"),
        ],
    );
    let id = home.start(&["serve it"]);
    let started = Instant::now();
    while !home.root().join("running.txt").exists() {
        assert!(started.elapsed() < WAIT, "the command never started");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(is_there(&mark));

    let stopped = home.run(&["sessions", "stop", &id]);
    assert!(stopped.status.success(), "{}", stderr(&stopped));
    assert_eq!(stdout(&stopped).trim(), format!("stopped session {id}"));
    let session = home.once(&id, "stopped");
    assert_eq!(session["reason"], Value::Null, "the user knows why");
    assert_eq!(session["pid"], Value::Null);
    let asked = Instant::now();
    while is_there(&mark) {
        assert!(asked.elapsed() < WAIT, "the command outlived its run");
        std::thread::sleep(Duration::from_millis(50));
    }

    // Asking again changes nothing, and the next run is not stopped by it.
    let again = home.run(&["sessions", "stop", &id]);
    assert_eq!(
        stdout(&again).trim(),
        format!("session {id} is not running")
    );
    let more = home.run(&["ask", "--resume", &id, "go on"]);
    assert_eq!(stdout(&more).trim(), "not reached", "{}", stderr(&more));
}

/// The model said that the build goes on by itself, the run ended with 0, and nobody was
/// told that the build ended with it.
#[test]
fn a_command_that_still_runs_at_the_end_is_told_of_and_named() {
    let command = spelled("sleep 120", "Start-Sleep 120");
    let arguments = json!({ "action": "run", "command": command, "yield_time_ms": 100 });
    let home = Home::new(
        "permission_mode = 'full-access'\n",
        vec![
            Turn::call("c1", "shell", &arguments.to_string()),
            Turn::text("The build is running."),
            Turn::text("It is stopped with this run."),
            Turn::text("one request too many"),
        ],
    );
    let run = home.run(&["ask", "--json", "build it"]);
    assert_eq!(run.status.code(), Some(0), "{}", stderr(&run));
    let requests = home.provider.requests();
    assert_eq!(requests.len(), 3, "it is told once: {}", stdout(&run));
    let body: Value = serde_json::from_str(&requests[2].body).expect("body");
    let note = body["messages"].as_array().expect("messages").last();
    let note = note.expect("a note")["content"].to_string();
    assert!(
        note.contains(&format!("Still running: `{command}`")),
        "{note}"
    );
    let said = format!(
        "rune: stopped when the run ended: {command}
"
    );
    assert!(stderr(&run).contains(&said), "{}", stderr(&run));
    let result: Value = serde_json::from_slice(&run.stdout).expect("json");
    assert_eq!(result["stopped_commands"], json!([command]));
    assert_eq!(
        result["output"],
        "The build is running.

It is stopped with this run."
    );
    assert_eq!(result["notes"]["still_running"], 1);
}

/// It went on, paid for every request and ended with 0, and its answer reached nobody.
#[test]
fn a_run_whose_reader_left_stops_and_does_not_end_as_a_success() {
    let look = json!({ "action": "run", "command": "echo looked" }).to_string();
    let config = "permission_mode = 'full-access'\n";
    let turns = vec![
        Turn::call("c1", "shell", &look),
        Turn::call("c2", "shell", &look),
        Turn::text("the answer"),
    ];
    let home = Home::new(config, turns);
    let mut run = home
        .command(&["ask", "look"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("rune");
    drop(run.stdout.take());
    let run = run.wait_with_output().expect("the run");
    assert_eq!(run.status.code(), Some(1), "{}", stderr(&run));
    let said = "nobody reads the output any more";
    assert!(stderr(&run).contains(said), "{}", stderr(&run));
    assert!(home.provider.request_count() < 3, "it went on");

    // An answer of one request has no later step to notice it at.
    let mut held = Turn::text("the answer");
    held.delay_ms = 1_500;
    let home = Home::new(config, vec![held]);
    let mut run = home
        .command(&["ask", "look"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("rune");
    let asked = Instant::now();
    while home.provider.request_count() == 0 {
        assert!(asked.elapsed() < WAIT, "nothing was asked");
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(run.stdout.take());
    let run = run.wait_with_output().expect("the run");
    assert_eq!(run.status.code(), Some(1), "{}", stderr(&run));
    let said = "the answer could not be written";
    assert!(stderr(&run).contains(said), "{}", stderr(&run));
}

/// Every log of a build had them.
#[test]
fn what_a_run_says_in_a_pipe_has_no_escape_codes() {
    let write = json!({ "path": "README.md", "content": "x" }).to_string();
    let home = Home::new(
        "permission_mode = 'full-access'\n",
        vec![Turn::call("c1", "write_file", &write), Turn::text("done")],
    );
    // One nobody has read is not written over, which is said.
    std::fs::write(home.root().join("README.md"), "mine").expect("file");
    let mut command = home.command(&["ask", "change it"]);
    let run = command.env_remove("NO_COLOR").output().expect("rune");
    let said = stderr(&run);
    assert!(said.contains("Notice: "), "{said}");
    assert!(!said.contains('\u{1b}'), "{said}");
}

#[test]
fn a_run_that_cannot_start_says_so_at_once_and_one_that_fails_later_in_the_list() {
    let home = Home::new(
        "",
        vec![Turn::http_error(
            404,
            r#"{"error":{"message":"no model named fixture-model"}}"#,
        )],
    );
    let output = home
        .command(&["ask", "--background", "say hello"])
        .env_remove("RUNE_ACP_TEST_KEY")
        .output()
        .expect("rune");
    assert!(!output.status.success());
    assert!(stderr(&output).contains("RUNE_ACP_TEST_KEY"), "{output:?}");
    assert_eq!(stdout(&output), "");
    assert!(home.sessions().is_empty());
    let left = std::fs::read_dir(home.root().join("state").join("sessions")).expect("sessions");
    assert_eq!(left.count(), 0, "nothing is left behind");

    let id = home.start(&["say hello"]);
    let failed = home.once(&id, "failed");
    let reason = failed["reason"].as_str().expect("a reason");
    assert!(reason.contains("no model named fixture-model"), "{reason}");

    for flag in ["--no-save", "--jsonl"] {
        let refused = home.run(&["ask", "--background", flag, "say hello"]);
        assert!(!refused.status.success());
        assert!(stderr(&refused).contains(flag), "{}", stderr(&refused));
    }
}

#[test]
fn a_spending_limit_holds_in_the_background() {
    let home = Home::new(
        "[models.chat_completions]\nid = 'fixture-model'\n\
         prices = { input = 10000000, output = 10000000 }\n",
        vec![
            Turn::call("r1", "read_file", r#"{"path":"notes.txt"}"#),
            Turn::text("not reached"),
        ],
    );
    std::fs::write(home.root().join("notes.txt"), "a note").expect("notes");
    let id = home.start(&["--max-cost", "0.01", "read it"]);
    let failed = home.once(&id, "failed");
    let reason = failed["reason"].as_str().expect("a reason");
    assert!(reason.contains("limit"), "{reason}");
    assert_eq!(home.provider.request_count(), 1);
}

/// Closing the terminal a run was started in leaves the run alone.
#[cfg(windows)]
#[test]
fn closing_the_console_does_not_end_the_run() {
    let held = Held::start();
    let home = Home::over(&held);
    let command = home.command(&[]);
    let environment: Vec<(String, String)> = command
        .get_envs()
        .filter_map(|(name, value)| {
            Some((
                name.to_string_lossy().into_owned(),
                value?.to_string_lossy().into_owned(),
            ))
        })
        .collect();
    let environment: Vec<(&str, &str)> = environment
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let mut console = support::conpty::ConPty::spawn(
        &[
            env!("CARGO_BIN_EXE_rune"),
            "ask",
            "--background",
            "take your time",
        ],
        &environment,
        home.root(),
        80,
        24,
    )
    .expect("the console starts");
    console
        .wait_for("started session", WAIT)
        .unwrap_or_else(|message| panic!("{message}"));
    drop(console);
    let id = home.sessions()[0]["id"].as_str().expect("id").to_owned();
    home.once(&id, "working");
    held.release();
    home.once(&id, "done");
}

/// Closing the terminal a run was started in leaves the run alone.
#[cfg(unix)]
#[test]
fn closing_the_terminal_does_not_end_the_run() {
    // A shell that leads the terminal's session waits there, so the hangup
    // reaches everything in the foreground.
    const TERMINAL: &str = r#"
import fcntl, os, pty, subprocess, sys, termios
master, slave = pty.openpty()
def lead():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)
shell = subprocess.Popen(
    ["/bin/sh", "-c", '"$0" ask --background "take your time"; echo ready; exec sleep 60', sys.argv[1]],
    stdin=slave, stdout=slave, stderr=slave, preexec_fn=lead)
os.close(slave)
seen = b""
while b"ready" not in seen:
    seen += os.read(master, 4096)
os.close(master)
shell.wait(timeout=30)
sys.exit(0 if b"started session" in seen else seen.decode())
"#;
    let held = Held::start();
    let home = Home::over(&held);
    let command = home.command(&[]);
    let status = Command::new("python3")
        .args(["-c", TERMINAL, env!("CARGO_BIN_EXE_rune")])
        .env_clear()
        .envs(
            command
                .get_envs()
                .filter_map(|(name, value)| Some((name.to_owned(), value?.to_owned()))),
        )
        .current_dir(home.root())
        .status()
        .expect("python3 is required for the terminal test");
    assert!(status.success());
    let id = home.sessions()[0]["id"].as_str().expect("id").to_owned();
    home.once(&id, "working");
    held.release();
    home.once(&id, "done");
}

/// The first command of a new user decides who can read Rune's folders. One that
/// saves nothing must not leave them open, or the next run is refused for it.
#[test]
fn a_first_run_that_saves_nothing_leaves_the_next_one_a_private_folder() {
    let home = Home::new("", vec![Turn::text("one"), Turn::text("two")]);
    for flags in [&["ask", "--no-save", "hi"][..], &["ask", "hi"]] {
        let output = home.run(flags);
        assert!(output.status.success(), "{flags:?}: {output:?}");
    }
}

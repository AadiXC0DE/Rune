//! Waiting until a plan or usage limit resets and going on then: the same turn,
//! nothing sent or run twice, and only when somebody agreed.
//!
//! The clock of these tests is a file, so hours pass in an instant.

#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

mod support;
#[path = "support/two_providers.rs"]
mod two_providers;

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use rune_testkit::routes::{Asked, Reply, RouteServer};
use serde_json::{Value, json};
use two_providers::Home;

/// Longest something is waited for on a slow machine.
const PATIENCE: Duration = Duration::from_secs(60);
const HOUR: u64 = 3_600;

/// The clock of the runs a test starts.
struct Clock(PathBuf);

impl Clock {
    fn of(home: &Home) -> Self {
        Self(home.root.path().join("clock"))
    }

    /// Lets this many seconds pass, counted from the start of the test. The
    /// steady clock does not move, as while a computer sleeps.
    fn pass(&self, seconds: u64) {
        // Replaced whole, so that no run reads half a number.
        let new = self.0.with_extension("new");
        std::fs::write(&new, seconds.to_string()).expect("clock");
        // Windows refuses while a run has the file open.
        until("moved the clock", || std::fs::rename(&new, &self.0).ok());
    }

    /// The same clock, running fast until the test ends.
    fn hurry(self) -> Hurry {
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            let mut seconds = 0;
            while !stopping.load(Ordering::SeqCst) {
                seconds += 20;
                self.pass(seconds);
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        Hurry(stop, Some(thread))
    }
}

struct Hurry(Arc<AtomicBool>, Option<std::thread::JoinHandle<()>>);

impl Drop for Hurry {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
        if let Some(thread) = self.1.take() {
            let _ = thread.join();
        }
    }
}

/// Ends with the test, whatever becomes of it.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Running {
    fn start(command: &mut Command) -> Self {
        Self(
            command
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("rune"),
        )
    }

    /// What it printed, once it has ended.
    fn end(mut self) -> (Option<i32>, String, String) {
        let read = |stream: &mut dyn std::io::Read| {
            let mut text = String::new();
            stream.read_to_string(&mut text).expect("output");
            text
        };
        let stdout = read(self.0.stdout.as_mut().expect("stdout"));
        let stderr = read(self.0.stderr.as_mut().expect("stderr"));
        (self.0.wait().expect("ended").code(), stdout, stderr)
    }

    fn end_with_json(self) -> Value {
        let (code, stdout, stderr) = self.end();
        serde_json::from_str(&stdout).unwrap_or_else(|_| panic!("{code:?} {stdout} {stderr}"))
    }
}

fn until<T>(what: &str, mut found: impl FnMut() -> Option<T>) -> T {
    let began = Instant::now();
    loop {
        if let Some(found) = found() {
            return found;
        }
        assert!(began.elapsed() < PATIENCE, "never {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn call() -> Reply {
    call_of("read_file", &json!({"path": "f0.txt"}))
}

fn call_of(name: &str, arguments: &Value) -> Reply {
    Reply::events(&[
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{
            "index":0,"id":"c","type":"function",
            "function":{"name":name,"arguments":arguments.to_string()}
        }]}}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
    ])
}

fn used_up(more: &Value) -> Reply {
    let mut error =
        json!({"type": "usage_limit_reached", "message": "The usage limit has been reached"});
    for (key, value) in more.as_object().into_iter().flatten() {
        error[key] = value.clone();
    }
    Reply::error(429, &json!({ "error": error }))
}

fn in_hours(hours: u64) -> Reply {
    used_up(&json!({"resets_in_seconds": hours * HOUR}))
}

/// A provider that has one file read, and refuses the next requests with what
/// `refusal` gives for their number, until it gives nothing.
fn provider(refusal: impl Fn(usize) -> Option<Reply> + Send + Sync + 'static) -> RouteServer {
    let refused = AtomicUsize::new(0);
    RouteServer::start(move |asked| {
        if asked.path != "/v1/chat/completions" {
            return Reply::missing();
        }
        if !asked.body.contains("\"role\":\"tool\"") {
            return call();
        }
        refusal(refused.fetch_add(1, Ordering::SeqCst))
            .unwrap_or_else(|| Reply::chat(&["WENT ON"], &json!({})))
    })
}

fn chats(server: &RouteServer) -> Vec<Asked> {
    server
        .asked()
        .into_iter()
        .filter(|asked| asked.path == "/v1/chat/completions")
        .collect()
}

fn home(server: &RouteServer) -> Home {
    let home = Home::new(
        server,
        server,
        "permission_mode = 'full-access'\nauto_upgrade = false\n",
    );
    // One provider, so that nothing but waiting is offered.
    std::fs::remove_file(home.root.path().join("state/connections.json")).expect("forgotten");
    home
}

fn rune(home: &Home, arguments: &[&str]) -> Command {
    let mut command = home.command();
    command
        .args(arguments)
        .env("RUNE_DEBUG_CLOCK", home.root.path().join("clock"));
    command
}

fn sessions(home: &Home, arguments: &[&str]) -> String {
    let output = rune(home, &[&["sessions"], arguments].concat())
        .output()
        .expect("sessions");
    String::from_utf8(output.stdout).expect("text")
}

/// The only session, once it waits for a limit.
fn waiting(home: &Home) -> Value {
    until("waiting", || {
        let listed: Value = serde_json::from_str(&sessions(home, &["--json"])).ok()?;
        let session = listed["sessions"].as_array()?.first()?.clone();
        (session["state"] == "waiting_for_limit").then_some(session)
    })
}

#[test]
fn a_run_waits_for_the_reset_and_sends_the_same_request() {
    let first = provider(|number| (number == 0).then(|| in_hours(3)));
    let home = home(&first);
    let clock = Clock::of(&home);
    let run = Running::start(&mut rune(
        &home,
        &["ask", "--json", "--wait-for-limit", "4h", "read it"],
    ));
    let session = waiting(&home);
    let goes_on = session["until"].as_str().expect("until").to_owned();
    assert!(goes_on.ends_with(":00Z"), "a full minute: {goes_on}");
    let listed = sessions(&home, &[]);
    assert!(listed.contains("  waiting  "), "{listed}");
    assert!(listed.contains("waiting until "), "{listed}");
    // Not a second too early.
    clock.pass(3 * HOUR - 60);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(chats(&first).len(), 2);

    clock.pass(3 * HOUR + 60);
    let result = run.end_with_json();
    assert_eq!(result["output"], "WENT ON", "{result}");
    assert_eq!(result["exit_code"], 0);
    let waited = result["limit_wait_ms"].as_u64().expect("what was waited");
    assert!(
        (3 * HOUR * 1000..4 * HOUR * 1000).contains(&waited),
        "{waited}"
    );
    let sent = chats(&first);
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[1].body, sent[2].body);
    assert_eq!(result["tool_calls"].as_array().map(Vec::len), Some(1));
    assert_eq!(sessions(&home, &["--json"]).matches("\"done\"").count(), 1);
}

/// The moment so many hours from now, in seconds since the epoch.
fn seconds_in(hours: u64) -> u64 {
    let since = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("now");
    since.as_secs() + hours * HOUR
}

#[test]
fn every_way_a_provider_names_the_reset_is_understood() {
    let at = seconds_in;
    let text = |format: &str| {
        jiff::Timestamp::from_second(i64::try_from(at(2)).expect("time"))
            .expect("time")
            .strftime(format)
            .to_string()
    };
    let plain = || used_up(&json!({}));
    let forms: [(&str, Reply); 8] = [
        ("seconds", plain().with_header("Retry-After", "7200")),
        (
            "a date",
            plain().with_header("Retry-After", &text("%a, %d %b %Y %H:%M:%S GMT")),
        ),
        (
            "milliseconds",
            plain().with_header("retry-after-ms", "7200000"),
        ),
        (
            "resets_in_seconds",
            used_up(&json!({"resets_in_seconds": 7_200})),
        ),
        ("resets_at", used_up(&json!({"resets_at": at(2)}))),
        (
            "reset_at",
            used_up(&json!({"reset_at": text("%Y-%m-%dT%H:%M:%SZ")})),
        ),
        (
            "a gateway's header",
            used_up(&json!({"metadata": {"headers": {
                "X-RateLimit-Reset": (at(2) * 1_000).to_string()}}})),
        ),
        (
            "a sentence",
            used_up(&json!({"message": text(
                "You have reached your API usage limits. You will regain access on %Y-%m-%d at %H:%M UTC."
            )})),
        ),
    ];
    for (form, reply) in forms {
        let first = provider(move |number| (number == 0).then(|| reply.clone()));
        let home = home(&first);
        let run = Running::start(&mut rune(
            &home,
            &["ask", "--json", "--wait-for-limit", "3h", "read it"],
        ));
        waiting(&home);
        Clock::of(&home).pass(2 * HOUR + 60);
        let result = run.end_with_json();
        assert_eq!(result["output"], "WENT ON", "{form}: {result}");
    }
}

#[test]
fn a_moment_is_one_of_the_providers_clock() {
    // That clock is a day ahead of the one here.
    let there = i64::try_from(seconds_in(24)).expect("time");
    let there = jiff::Timestamp::from_second(there).expect("time");
    let (date, resets) = (
        there.strftime("%a, %d %b %Y %H:%M:%S GMT").to_string(),
        there.as_second() + 7_200,
    );
    let first = provider(move |number| {
        (number == 0).then(|| used_up(&json!({"resets_at": resets})).with_header("Date", &date))
    });
    let home = home(&first);
    let run = Running::start(&mut rune(
        &home,
        &["ask", "--json", "--wait-for-limit", "3h", "read it"],
    ));
    waiting(&home);
    Clock::of(&home).pass(2 * HOUR + 60);
    assert_eq!(run.end_with_json()["output"], "WENT ON");
}

#[test]
fn a_run_that_was_not_told_to_wait_says_how() {
    // Not on the hour: on a full minute nothing would have to be rounded up.
    let resets = json!({"resets_in_seconds": 3 * HOUR + 30 * 60});
    let first = provider(move |_| Some(used_up(&resets)));
    let home = home(&first);
    let (code, _, said) = Running::start(&mut rune(&home, &["ask", "read it"])).end();
    assert_eq!(code, Some(1), "{said}");
    // Rounded up to hours.
    assert!(
        said.contains("add `--wait-for-limit 4h` to wait until "),
        "{said}"
    );
    assert_eq!(chats(&first).len(), 2);

    // It cannot be said when, so nothing is promised.
    let first = provider(|_| Some(used_up(&json!({}))));
    let home = self::home(&first);
    let run = &["ask", "--wait-for-limit", "9h", "read it"];
    let (code, _, said) = Running::start(&mut rune(&home, run)).end();
    assert_eq!(code, Some(1), "{said}");
    assert!(!said.contains("wait-for-limit"), "{said}");
    assert_eq!(chats(&first).len(), 2);

    let (code, _, said) =
        Running::start(&mut rune(&home, &["ask", "--wait-for-limit", "soon", "x"])).end();
    assert_ne!(code, Some(0));
    assert!(said.contains("`soon` is not a length of time"), "{said}");
}

#[test]
fn several_limits_count_together_and_the_time_limit_holds() {
    let first = provider(|_| Some(in_hours(3)));
    let home = home(&first);
    let clock = Clock::of(&home);
    let run = Running::start(&mut rune(
        &home,
        &["ask", "--json", "--wait-for-limit", "5h", "read it"],
    ));
    waiting(&home);
    clock.pass(3 * HOUR + 60);
    let result = run.end_with_json();
    let hint = result["error_detail"]["hint"].as_str().expect("a hint");
    assert!(
        hint.contains("later than --wait-for-limit or --timeout allows"),
        "{hint}"
    );
    let waited = result["limit_wait_ms"].as_u64().expect("what was waited");
    assert!(
        (3 * HOUR * 1000..4 * HOUR * 1000).contains(&waited),
        "{waited}"
    );
    assert_eq!(chats(&first).len(), 3);

    let first = provider(|_| Some(in_hours(3)));
    let home = self::home(&first);
    let began = Instant::now();
    let run = &[
        "ask",
        "--json",
        "--timeout",
        "600",
        "--wait-for-limit",
        "5h",
        "read it",
    ];
    let result = Running::start(&mut rune(&home, run)).end_with_json();
    assert_eq!(result["exit_code"], 1, "{result}");
    assert!(result["limit_wait_ms"].is_null(), "{result}");
    assert!(began.elapsed() < PATIENCE);
}

#[test]
fn a_reset_that_came_too_early_is_asked_about_a_few_times() {
    // Still in force at the time it named, and then it names none.
    let first = provider(|number| {
        Some(if number == 0 {
            in_hours(1)
        } else {
            used_up(&json!({}))
        })
    });
    let home = home(&first);
    let _hurry = Clock::of(&home).hurry();
    let run = &["ask", "--jsonl", "--wait-for-limit", "9h", "read it"];
    let (code, lines, said) = Running::start(&mut rune(&home, run)).end();
    assert_eq!(code, Some(1), "{said}");
    let waits: Vec<Value> = lines
        .lines()
        .map(|line| serde_json::from_str(line).expect("a record"))
        .filter(|record: &Value| record["type"] == "limit_wait")
        .collect();
    assert_eq!(waits.len(), 6, "{lines}");
    assert!(
        waits.iter().all(|wait| wait["until"].is_string()),
        "{waits:?}"
    );
    // The call, the refusal, one after the reset and one after each pause.
    assert_eq!(chats(&first).len(), 1 + 1 + 6);

    // It is over at the second look.
    let first = provider(|number| match number {
        0 => Some(in_hours(1)),
        1 => Some(used_up(&json!({"resets_in_seconds": 1}))),
        _ => None,
    });
    let home = self::home(&first);
    let _hurry = Clock::of(&home).hurry();
    let run = &["ask", "--json", "--wait-for-limit", "9h", "read it"];
    let result = Running::start(&mut rune(&home, run)).end_with_json();
    assert_eq!(result["output"], "WENT ON", "{result}");
}

#[test]
fn a_run_that_ended_while_it_waited_can_be_continued() {
    // Killed, and asked to end as the system does when it shuts down.
    for asked in [false, true] {
        if asked && cfg!(windows) {
            continue;
        }
        let first = provider(|number| (number == 0).then(|| in_hours(3)));
        let home = home(&first);
        let mut run = Running::start(&mut rune(
            &home,
            &["ask", "--wait-for-limit", "4h", "read it"],
        ));
        waiting(&home);
        if asked {
            let pid = run.0.id().to_string();
            assert!(
                Command::new("kill")
                    .args(["-TERM", &pid])
                    .status()
                    .expect("kill")
                    .success()
            );
        } else {
            run.0.kill().expect("killed");
        }
        run.end();
        assert!(sessions(&home, &[]).contains("  stopped  "));

        let run = &["ask", "--json", "--continue-turn", "last"];
        let result = Running::start(&mut rune(&home, run)).end_with_json();
        assert_eq!(result["output"], "WENT ON", "{result}");
        let sent = chats(&first);
        assert_eq!(sent.len(), 3);
        assert!(sent[2].body.contains("read it"));
        assert_eq!(sent[2].body.matches("\"role\":\"tool\"").count(), 1);
    }
}

#[test]
fn a_run_in_the_background_waits_too() {
    let first = provider(|number| (number == 0).then(|| in_hours(3)));
    let home = home(&first);
    let run = &[
        "ask",
        "--background",
        "--json",
        "--wait-for-limit",
        "4h",
        "read it",
    ];
    let started = Running::start(&mut rune(&home, run)).end_with_json();
    let id = started["session_id"].as_str().expect("an id").to_owned();
    waiting(&home);
    let output = rune(&home, &["session", "output", &id])
        .output()
        .expect("output");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains("rune: waiting until "), "{said}");
    Clock::of(&home).pass(3 * HOUR + 60);
    until("done", || {
        sessions(&home, &["--json"])
            .contains("\"done\"")
            .then_some(())
    });
    let output = rune(&home, &["session", "output", &id])
        .output()
        .expect("output");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "WENT ON");
}

#[test]
fn a_run_waits_when_its_subagent_reaches_the_limit() {
    const TASK: &str = "CHILD TASK";
    let refused = AtomicUsize::new(0);
    let first = RouteServer::start(move |asked| {
        if asked.path != "/v1/chat/completions" {
            return Reply::missing();
        }
        let messages = asked.json()["messages"].clone();
        let from_child = messages.as_array().into_iter().flatten().any(|message| {
            message["role"] == "user" && message["content"].to_string().contains(TASK)
        });
        if from_child {
            return if refused.fetch_add(1, Ordering::SeqCst) == 0 {
                in_hours(3)
            } else {
                Reply::chat(&["CHILD WENT ON"], &json!({}))
            };
        }
        if asked.body.contains("\"role\":\"tool\"") {
            assert!(asked.body.contains("CHILD WENT ON"), "{}", asked.body);
            return Reply::chat(&["WENT ON"], &json!({}));
        }
        call_of("subagent", &json!({"action": "run", "task": TASK}))
    });
    let home = home(&first);
    let run = Running::start(&mut rune(
        &home,
        &["ask", "--json", "--wait-for-limit", "4h", "delegate it"],
    ));
    waiting(&home);
    // It is listed as waiting a moment before the wait begins to count.
    std::thread::sleep(Duration::from_millis(300));
    Clock::of(&home).pass(3 * HOUR + 60);
    let result = run.end_with_json();
    assert_eq!(result["output"], "WENT ON", "{result}");
    assert!(
        result["limit_wait_ms"].as_u64() > Some(3 * HOUR * 1000),
        "{result}"
    );
}

/// A session that reads whole lines.
struct Lines {
    session: Running,
    input: std::process::ChildStdin,
    shown: Arc<Mutex<String>>,
    reading: std::thread::JoinHandle<()>,
}

impl Lines {
    /// Starts it with a first message.
    fn start(home: &Home) -> Self {
        let mut session = Running::start(rune(home, &["--accessible"]).stdin(Stdio::piped()));
        let input = session.0.stdin.take().expect("input");
        let output = BufReader::new(session.0.stdout.take().expect("output"));
        let shown = Arc::new(Mutex::new(String::new()));
        let kept = Arc::clone(&shown);
        let reading = std::thread::spawn(move || {
            for line in output.lines().map_while(Result::ok) {
                let mut kept = kept.lock().expect("shown");
                kept.push_str(&line);
                kept.push('\n');
            }
        });
        let mut lines = Self {
            session,
            input,
            shown,
            reading,
        };
        lines.say("read it");
        lines
    }

    fn say(&mut self, line: &str) {
        writeln!(self.input, "{line}").expect("typed");
    }

    /// Answers the question whether to wait, once it is shown: what is typed
    /// before it answers nothing.
    fn answer(&mut self, answer: &str) {
        until("asked", || {
            let shown = self.shown.lock().expect("shown");
            shown.contains("type y to go on at ").then_some(())
        });
        self.say(answer);
    }

    /// Leaves it and returns what it showed.
    fn leave(mut self) -> String {
        self.say("/quit");
        drop(self.input);
        self.reading.join().expect("read");
        self.shown.lock().expect("shown").clone()
    }
}

#[test]
fn a_session_of_lines_asks_and_then_goes_on_with_the_same_turn() {
    let first = provider(|number| (number == 0).then(|| in_hours(3)));
    let home = home(&first);
    let hurry = Clock::of(&home).hurry();
    let mut lines = Lines::start(&home);
    lines.answer("y");
    let shown = lines.leave();
    for said in ["type y to go on at ", "waiting until ", "WENT ON"] {
        assert!(shown.contains(said), "missing {said:?} in\n{shown}");
    }
    let sent = chats(&first);
    assert_eq!(sent.len(), 3, "{shown}");
    assert_eq!(sent[1].body, sent[2].body);
    drop(hurry);

    // A session closed while it waits leaves a turn that can be continued.
    let first = provider(|number| (number == 0).then(|| in_hours(3)));
    let home = self::home(&first);
    let mut lines = Lines::start(&home);
    lines.answer("y");
    waiting(&home);
    lines.session.0.kill().expect("killed");
    lines.session.0.wait().expect("ended");
    let run = &["ask", "--json", "--continue-turn", "last"];
    let result = Running::start(&mut rune(&home, run)).end_with_json();
    assert_eq!(result["output"], "WENT ON", "{result}");

    // Without a yes nothing is waited for and nothing is sent.
    let first = provider(|_| Some(in_hours(3)));
    let home = self::home(&first);
    let mut lines = Lines::start(&home);
    lines.answer("n");
    let shown = lines.leave();
    assert!(shown.contains("type y to go on at "), "{shown}");
    assert_eq!(chats(&first).len(), 2, "{shown}");

    // Nor is anything offered that could not be kept.
    let first = provider(|_| Some(used_up(&json!({}))));
    let home = self::home(&first);
    let shown = Lines::start(&home).leave();
    assert!(!shown.contains("go on at "), "{shown}");
}

/// What needs keys and a screen.
#[cfg(windows)]
mod console {
    use super::*;
    use two_providers::Keys;

    fn open(home: &Home) -> Keys {
        Keys::start_as(&rune(home, &[]), home)
    }

    #[test]
    fn waiting_is_a_choice_beside_another_provider() {
        let first = provider(|number| (number == 0).then(|| in_hours(3)));
        let second = RouteServer::start(|_| Reply::missing());
        let home = Home::new(
            &first,
            &second,
            "permission_mode = 'full-access'\nauto_upgrade = false\n",
        );
        let mut console = open(&home);
        console.submit("read it");
        // The other provider is under the highlight, and waiting is above it.
        console.see("> small");
        console.see("go on at ");
        assert_eq!(chats(&first).len(), 2);
        console.press("\u{1b}[A");
        console.see("> go on at ");
        console.press("\r");
        console.see("limit reached, going on at ");
        console.see("(in 3 h");
        console.see("esc stops waiting");
        // Typing goes on, and what was typed is still there after it.
        console.press("half a thought");
        console.see("> half a thought");
        Clock::of(&home).pass(3 * HOUR - 90);
        console.see("(in 2 min)");
        Clock::of(&home).pass(3 * HOUR + 60);
        console.see("WENT ON");
        console.see("> half a thought");
        let sent = chats(&first);
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[1].body, sent[2].body);
        assert!(chats(&second).is_empty());
    }

    #[test]
    fn escape_stops_waiting_and_enter_asks_again() {
        let first = provider(|number| (number == 0).then(|| in_hours(3)));
        let home = home(&first);
        let mut console = open(&home);
        console.submit("read it");
        console.see("when the limit of first resets?");
        std::thread::sleep(Duration::from_millis(1_000));
        console.press("y");
        console.see("esc stops waiting");
        console.press("\u{1b}");
        console.see("  interrupted");
        console.see("/ commands");
        assert_eq!(chats(&first).len(), 2);
        // An Enter right after the prompt opened may be a held one.
        std::thread::sleep(Duration::from_millis(500));
        console.press("\r");
        console.see("WENT ON");
        let sent = chats(&first);
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[1].body, sent[2].body);
    }
}

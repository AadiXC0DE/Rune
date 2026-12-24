//! Calls to MCP servers that take long: progress, jobs, giving up, and servers
//! that do none of it well. Every case runs over standard input and output and
//! over HTTP, against the same script.

// Integration tests assert by panicking.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[path = "fixtures/long_calls.rs"]
mod long_calls;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use long_calls::{After, Script};
use rune_context::mcp::{CallOutcome, Client, ServerConfig, Transport};
use rune_core::budget::{Budget, BudgetSet, LimitName};
use rune_core::config::Layer;
use rune_core::error::{ErrorCode, Result};
use serde_json::{Value, json};

/// Longest a wait for something that will happen may take on a slow machine.
const PATIENCE: Duration = Duration::from_secs(60);

/// A server of the script, over one transport.
struct Server {
    directory: tempfile::TempDir,
    config: ServerConfig,
}

impl Server {
    /// The script as a child process.
    fn stdio(jobs: bool) -> Self {
        let directory = tempfile::tempdir().expect("temp dir");
        let mut binary = std::env::current_exe().expect("test exe path");
        binary.pop();
        if binary.ends_with("deps") {
            binary.pop();
        }
        let binary = binary.join(format!("mcp-fixture{}", std::env::consts::EXE_SUFFIX));
        let scenario = if jobs {
            "long-calls"
        } else {
            "long-calls-only"
        };
        let log = directory.path().join("log");
        let command = vec![
            binary.to_string_lossy().into_owned(),
            scenario.to_owned(),
            log.to_string_lossy().into_owned(),
        ];
        let transport = Transport::Stdio {
            command,
            environment: BTreeMap::new(),
        };
        Self {
            config: config(transport),
            directory,
        }
    }

    /// The script behind an address, which answers with event streams.
    fn http(jobs: bool) -> Self {
        let directory = tempfile::tempdir().expect("temp dir");
        let script = Script::new(directory.path().join("log"), jobs);
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("address").port();
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(std::result::Result::ok) {
                let script = Arc::clone(&script);
                std::thread::spawn(move || serve(stream, &script));
            }
        });
        let transport = Transport::Http {
            url: format!("http://127.0.0.1:{port}/mcp"),
            headers: BTreeMap::new(),
            header_env: BTreeMap::new(),
            bearer_token_env: None,
        };
        Self {
            config: config(transport),
            directory,
        }
    }

    /// One server for each transport.
    fn both(jobs: bool) -> [Self; 2] {
        [Self::stdio(jobs), Self::http(jobs)]
    }

    fn is_local(&self) -> bool {
        matches!(self.config.transport, Transport::Stdio { .. })
    }

    /// A client connected to it.
    fn client(&self) -> Client {
        self.client_with(3_600_000)
    }

    /// A client whose calls take no longer than `limit` milliseconds.
    fn client_with(&self, limit: u64) -> Client {
        let mut limits = BudgetSet::new();
        limits
            .set(
                LimitName::McpCallLimitMs,
                Budget::Bounded(limit),
                Layer::Default,
            )
            .expect("limit");
        let client = Client::new(&limits);
        let report = client
            .connect_all(std::slice::from_ref(&self.config))
            .expect("connected");
        assert!(report.is_complete(), "{report:?}");
        client
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.log_path()).unwrap_or_default()
    }

    fn log_path(&self) -> PathBuf {
        self.directory.path().join("log")
    }

    /// The messages of one method the server received.
    fn received(&self, method: &str) -> Vec<Value> {
        self.log()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|message| message["method"] == method)
            .collect()
    }

    /// Waits for the server to receive a message of this method.
    fn wait_for(&self, method: &str) -> Value {
        let started = Instant::now();
        loop {
            if let Some(message) = self.received(method).pop() {
                return message;
            }
            assert!(started.elapsed() < PATIENCE, "no {method}: {}", self.log());
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn config(transport: Transport) -> ServerConfig {
    ServerConfig {
        name: "long".to_owned(),
        transport,
        enabled: true,
        required: false,
        startup_timeout_ms: 30_000,
        operation_timeout_ms: 2_000,
        restart_limit: 3,
        directory: None,
    }
}

/// Answers one HTTP request with an event stream, message by message.
fn serve(stream: TcpStream, script: &Script) {
    let mut reader = BufReader::new(stream.try_clone().expect("stream"));
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let line = line.trim().to_ascii_lowercase();
        if line.is_empty() {
            break;
        }
        if let Some(value) = line.strip_prefix("content-length:") {
            length = value.trim().parse().expect("length");
        }
    }
    let mut body = vec![0; length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let message = script.received(&String::from_utf8(body).expect("text"));
    let stream = Mutex::new(stream);
    let write = |text: &str| {
        let mut stream = stream.lock().expect("stream");
        stream
            .write_all(text.as_bytes())
            .and_then(|()| stream.flush())
            .is_ok()
    };
    if message.get("id").is_none() || message.get("method").is_none() {
        write("HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
        return;
    }
    let job = message["params"]["taskId"].as_str().unwrap_or_default();
    if message["method"] == "tasks/get" && job.starts_with("job-limited") {
        // Every other look comes too soon.
        static LOOKS: AtomicUsize = AtomicUsize::new(0);
        if LOOKS.fetch_add(1, Ordering::SeqCst).is_multiple_of(2) {
            write(
                "HTTP/1.1 429 Too Many Requests\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            );
            return;
        }
    }
    write("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n");
    let after = script.answer(&message, &|message| {
        write(&format!("event: message\ndata: {message}\n\n"))
    });
    if after == After::Die {
        // Without the end of a stream, as when the process behind it is gone.
        let _ = stream
            .lock()
            .expect("stream")
            .shutdown(std::net::Shutdown::Both);
    }
}

/// Runs one tool and returns its outcome with the lines that were passed on.
fn run(client: &Client, tool: &str) -> (Result<CallOutcome>, Vec<String>) {
    run_until(client, tool, &|| false)
}

fn run_until(
    client: &Client,
    tool: &str,
    cancelled: &dyn Fn() -> bool,
) -> (Result<CallOutcome>, Vec<String>) {
    let told = Mutex::new(Vec::new());
    let outcome = client.call_followed(&named(tool), &json!({}), cancelled, &|line| {
        told.lock().expect("told").push(line.to_owned());
    });
    (outcome, told.into_inner().expect("told"))
}

fn named(tool: &str) -> String {
    format!("mcp_long_{tool}")
}

#[test]
fn progress_is_passed_on_and_keeps_a_call_alive_past_the_timeout() {
    for server in Server::both(false) {
        let client = server.client();
        let started = Instant::now();
        let (outcome, told) = run(&client, "steps");
        // It took longer than the two seconds an operation may stay silent.
        assert_eq!(outcome.expect("the result").text, "read all");
        assert!(started.elapsed() > Duration::from_secs(3));
        assert_eq!(told.first().expect("a line"), "1 of 8: Reading [2J pages");
        assert!(told.len() >= 4, "{told:?}");
        let call = server.wait_for("tools/call");
        assert_eq!(call["params"]["_meta"]["progressToken"], call["id"]);
    }
}

#[test]
fn a_flood_of_reports_is_thinned_and_the_result_still_arrives() {
    for server in Server::both(false) {
        let client = server.client();
        let started = Instant::now();
        let (outcome, told) = run(&client, "flood");
        assert_eq!(outcome.expect("the result").text, "dry again");
        let most = started.elapsed().as_millis() / 250 + 1;
        assert!(!told.is_empty() && told.len() as u128 <= most, "{told:?}");
    }
}

#[test]
fn a_report_about_another_call_is_not_passed_on() {
    for server in Server::both(false) {
        let (outcome, told) = run(&server.client(), "stranger");
        assert_eq!(outcome.expect("the result").text, "only the result");
        assert!(told.is_empty(), "{told:?}");
    }
}

#[test]
fn reports_for_ever_do_not_outlast_the_limit_for_one_call() {
    for server in Server::both(false) {
        let client = server.client_with(3_000);
        let started = Instant::now();
        let (outcome, told) = run(&client, "forever");
        let error = outcome.expect_err("given up");
        assert_eq!(error.code(), ErrorCode::Timeout, "{error}");
        assert!(error.message().contains("still at work"), "{error}");
        assert!(
            error
                .hint()
                .is_some_and(|hint| hint.contains("mcp_call_limit_ms")),
            "{error}"
        );
        assert!(started.elapsed() >= Duration::from_secs(3));
        assert_eq!(told, ["still at it"]);
        let notice = server.wait_for("notifications/cancelled");
        assert_eq!(
            notice["params"]["requestId"],
            server.wait_for("tools/call")["id"]
        );
        // The next call is served.
        let (outcome, _) = run(&client, "plain");
        assert_eq!(outcome.expect("the result").text, "a plain result");
    }
}

#[test]
fn a_server_that_never_answers_is_given_up_after_the_timeout_and_told() {
    for server in Server::both(false) {
        let client = server.client();
        let (outcome, told) = run(&client, "silent");
        let error = outcome.expect_err("given up");
        assert_eq!(error.code(), ErrorCode::Timeout, "{error}");
        assert!(error.message().contains("within 2000 ms"), "{error}");
        assert!(told.is_empty(), "{told:?}");
        let notice = server.wait_for("notifications/cancelled");
        assert_eq!(
            notice["params"]["requestId"],
            server.wait_for("tools/call")["id"]
        );
        let (outcome, _) = run(&client, "plain");
        assert_eq!(outcome.expect("the result").text, "a plain result");
    }
}

#[test]
fn a_cancelled_call_is_cancelled_at_the_server() {
    for server in Server::both(false) {
        let client = server.client();
        let called = || !server.received("tools/call").is_empty();
        let (outcome, _) = run_until(&client, "silent", &called);
        let error = outcome.expect_err("cancelled");
        assert_eq!(error.code(), ErrorCode::Cancelled, "{error}");
        let notice = server.wait_for("notifications/cancelled");
        assert_eq!(
            notice["params"],
            json!({
                "requestId": server.wait_for("tools/call")["id"],
                "reason": "the user stopped the call",
            })
        );
        let (outcome, _) = run(&client, "plain");
        assert_eq!(outcome.expect("the result").text, "a plain result");
    }
}

#[test]
fn a_server_that_dies_in_the_middle_of_a_call_fails_it_once() {
    for server in Server::both(false) {
        let client = server.client();
        let (outcome, told) = run(&client, "dies");
        outcome.expect_err("the server is gone");
        assert_eq!(told, ["1 of 2: last words"]);
        assert_eq!(server.received("tools/call").len(), 1);
        let (outcome, _) = run(&client, "plain");
        assert_eq!(outcome.expect("the result").text, "a plain result");
    }
}

#[test]
fn a_job_is_followed_until_it_is_done_and_its_result_is_the_calls() {
    for server in Server::both(true) {
        let client = server.client();
        let (outcome, told) = run(&client, "job");
        let outcome = outcome.expect("the result");
        assert_eq!(outcome.text, "the job's result");
        assert!(!outcome.is_error);
        assert_eq!(
            told,
            ["queued", "part 1 of 3", "part 2 of 3", "part 3 of 3"]
        );
        let call = server.wait_for("tools/call");
        assert_eq!(call["params"]["task"], json!({ "ttl": 3_600_000 }));
        let looks = server.received("tasks/get");
        assert_eq!(looks.len(), 3, "{looks:?}");
        assert_eq!(looks[0]["params"], json!({ "taskId": "job#1" }));
        assert_eq!(server.received("tasks/result").len(), 1);
        assert!(server.received("tasks/cancel").is_empty());
        // A tool that is no job is still called as one is not.
        run(&client, "plain").0.expect("the result");
        let plain = server.wait_for("tools/call");
        assert!(plain["params"].get("task").is_none(), "{plain}");
    }
}

#[test]
fn a_job_that_fails_fails_the_call_with_what_the_tool_said() {
    for server in Server::both(true) {
        let client = server.client();
        let outcome = run(&client, "job-fails").0.expect("a result");
        assert!(outcome.is_error);
        assert_eq!(outcome.text, "the build broke");
        // Its status says so, whatever the result leaves out.
        let outcome = run(&client, "job-fails-quietly").0.expect("a result");
        assert!(outcome.is_error);
        assert_eq!(outcome.text, "the build broke");
        let error = run(&client, "job-breaks").0.expect_err("an error");
        assert_eq!(error.message(), "the tool threw");
    }
}

/// Both were given up as lost while the job went on.
#[test]
fn a_job_outlasts_a_server_that_is_busy_or_asked_too_soon() {
    for server in Server::both(true) {
        let client = server.client();
        for tool in ["job-busy", "job-limited"] {
            let (outcome, _) = run(&client, tool);
            assert_eq!(
                outcome.expect("a result").text,
                "the job's result",
                "{tool}"
            );
        }
        assert!(server.received("tasks/cancel").is_empty());
    }
}

#[test]
fn a_cancelled_job_is_ended_at_the_server_which_goes_on() {
    for server in Server::both(true) {
        let client = server.client();
        let looked = || !server.received("tasks/get").is_empty();
        let (outcome, _) = run_until(&client, "job-forever", &looked);
        let error = outcome.expect_err("cancelled");
        assert_eq!(error.code(), ErrorCode::Cancelled, "{error}");
        assert_eq!(
            server.wait_for("tasks/cancel")["params"],
            json!({ "taskId": "job-forever#1" })
        );
        // Jobs have a cancellation of their own, and nothing else is ended.
        assert!(server.received("notifications/cancelled").is_empty());
        assert!(client.server("long").expect("status").connected);
        run(&client, "plain").0.expect("the result");
        assert_eq!(server.received("initialize").len(), 1);
    }
}

#[test]
fn a_job_that_never_ends_is_ended_at_the_limit_for_one_call() {
    for server in Server::both(true) {
        let error = run(&server.client_with(2_500), "job-forever")
            .0
            .expect_err("given up");
        assert_eq!(error.code(), ErrorCode::Timeout, "{error}");
        assert!(error.message().contains("was not done after 2500 ms"));
        server.wait_for("tasks/cancel");
    }
}

#[test]
fn a_job_its_server_lost_is_reported_as_lost_and_not_run_again() {
    for server in Server::both(true) {
        let client = server.client();
        for (tool, why) in [
            // Gone with its process. Over HTTP it stays out of reach.
            ("job-dies", None),
            ("job-forgotten", Some("Task not found")),
        ] {
            let error = run(&client, tool).0.expect_err("lost");
            let lost = format!("lost the job it was running for `{tool}`");
            assert!(error.message().contains(&lost), "{error}");
            assert!(
                why.is_none_or(|why| error.message().contains(why)),
                "{error}"
            );
            assert!(error.hint().is_some_and(|hint| hint.contains("look")));
            let calls = server.received("tools/call");
            let of = calls
                .iter()
                .filter(|call| call["params"]["name"] == tool)
                .count();
            assert_eq!(of, 1, "{calls:?}");
        }
        run(&client, "plain").0.expect("the next call is served");
    }
}

#[test]
fn a_job_can_ask_the_client_something_and_go_on() {
    let server = Server::stdio(true);
    let outcome = run(&server.client(), "job-asks").0.expect("a result");
    assert_eq!(outcome.text, "went on after the answer");
}

#[test]
fn a_running_call_holds_up_neither_other_calls_nor_the_state_of_the_servers() {
    for server in Server::both(true) {
        let other = Server::stdio(false);
        let mut second = other.config.clone();
        second.name = "other".to_owned();
        let client = Client::new(&BudgetSet::new());
        client
            .connect_all(&[server.config.clone(), second])
            .expect("connected");
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let job = scope
                .spawn(|| run_until(&client, "job-forever", &|| stop.load(Ordering::SeqCst)).0);
            server.wait_for("tasks/get");
            // The same server answers between two looks at the job.
            assert_eq!(
                run(&client, "plain").0.expect("served").text,
                "a plain result"
            );
            stop.store(true, Ordering::SeqCst);
            job.join().expect("ended").expect_err("cancelled");

            stop.store(false, Ordering::SeqCst);
            let call =
                scope.spawn(|| run_until(&client, "forever", &|| stop.load(Ordering::SeqCst)).0);
            let started = Instant::now();
            while !server.log().contains("\"forever\"") {
                assert!(started.elapsed() < PATIENCE);
                std::thread::sleep(Duration::from_millis(10));
            }
            // While that call is running, all of this answers.
            assert!(client.tools().len() > 14);
            assert!(client.server("long").expect("status").connected);
            assert_eq!(client.server_count(), (2, 2));
            let busy = client.reconnect("long").expect_err("busy");
            assert!(busy.message().contains("is running a call"), "{busy}");
            let served = client.call("mcp_other_plain", &json!({})).expect("served");
            assert_eq!(served.text, "a plain result");
            assert!(!call.is_finished());
            stop.store(true, Ordering::SeqCst);
            call.join().expect("ended").expect_err("cancelled");
        });
    }
}

#[test]
fn ending_the_client_ends_a_call_that_is_running() {
    for server in Server::both(false) {
        let client = server.client();
        std::thread::scope(|scope| {
            let call = scope.spawn(|| run(&client, "forever").0);
            server.wait_for("tools/call");
            client.shutdown();
            let error = call.join().expect("ended").expect_err("stopped");
            assert_eq!(error.code(), ErrorCode::Cancelled, "{error}");
        });
    }
}

#[test]
fn a_server_that_knows_nothing_of_it_gets_the_requests_it_always_got() {
    for server in Server::both(false) {
        let client = server.client();
        let outcome = client
            .call(&named("job"), &json!({ "b": 1, "a": 2 }))
            .expect_err("a plain call, which this tool refuses");
        assert_eq!(outcome.message(), "this tool runs as a task");
        client.shutdown();
        let version = env!("CARGO_PKG_VERSION");
        // Nothing but the progress token is new, and it is asked for only where
        // it is of use.
        assert_eq!(
            server.log().lines().collect::<Vec<_>>(),
            [
                format!(
                    r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2025-11-25","capabilities":{{"roots":{{}}}},"clientInfo":{{"name":"rune","version":"{version}"}}}}}}"#
                ),
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_owned(),
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#.to_owned(),
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"job","arguments":{"b":1,"a":2},"_meta":{"progressToken":3}}}"#
                    .to_owned(),
            ],
            "local: {}",
            server.is_local()
        );
    }
}

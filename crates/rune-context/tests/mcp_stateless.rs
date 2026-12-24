//! Servers that take no handshake, and how they are told from those that do:
//! what a start costs, what is remembered, and what a request, a question, a job
//! and a cancellation look like there. Every case runs over standard input and
//! output and over HTTP, against the same script, unless only one has it.

// Integration tests assert by panicking.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[path = "fixtures/stateless.rs"]
mod stateless;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rune_context::mcp::client::Authorizer;
use rune_context::mcp::{CallOutcome, Client, ConnectReport, ServerConfig, Transport};
use rune_core::budget::{Budget, BudgetSet, LimitName};
use rune_core::config::Layer;
use rune_core::error::{ErrorCode, Result};
use serde_json::{Value, json};
use stateless::Script;

/// Longest a wait for something that will happen may take on a slow machine.
const PATIENCE: Duration = Duration::from_secs(60);

const REVISION: &str = "2026-07-28";

type Headers = BTreeMap<String, String>;

/// A server of the script, over one transport.
struct Server {
    directory: tempfile::TempDir,
    config: ServerConfig,
    /// The method and headers of each HTTP request.
    headers: Arc<Mutex<Vec<(String, Headers)>>>,
}

impl Server {
    fn stdio(kind: &str) -> Self {
        let directory = folder(kind);
        let mut binary = std::env::current_exe().expect("test exe path");
        binary.pop();
        if binary.ends_with("deps") {
            binary.pop();
        }
        let binary = binary.join(format!("mcp-fixture{}", std::env::consts::EXE_SUFFIX));
        let command = vec![
            binary.to_string_lossy().into_owned(),
            "stateless".to_owned(),
            directory.path().to_string_lossy().into_owned(),
        ];
        Self {
            config: config(Transport::Stdio {
                command,
                environment: BTreeMap::new(),
            }),
            directory,
            headers: Arc::default(),
        }
    }

    fn http(kind: &str) -> Self {
        let directory = folder(kind);
        let script = Script::new(directory.path().to_owned());
        let headers: Arc<Mutex<Vec<(String, Headers)>>> = Arc::default();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("address").port();
        let seen = Arc::clone(&headers);
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(std::result::Result::ok) {
                let (script, seen) = (Arc::clone(&script), Arc::clone(&seen));
                std::thread::spawn(move || serve(stream, &script, &seen));
            }
        });
        Self {
            config: config(Transport::Http {
                url: format!("http://127.0.0.1:{port}/mcp"),
                headers: BTreeMap::new(),
                header_env: BTreeMap::new(),
                bearer_token_env: None,
            }),
            directory,
            headers,
        }
    }

    fn both(kind: &str) -> [Self; 2] {
        [Self::stdio(kind), Self::http(kind)]
    }

    fn is_local(&self) -> bool {
        matches!(self.config.transport, Transport::Stdio { .. })
    }

    /// Puts a server of another kind behind the same command or address.
    fn becomes(&self, kind: &str) {
        std::fs::write(self.directory.path().join("kind"), kind).expect("kind");
        let _ = std::fs::remove_file(self.directory.path().join("log"));
        self.headers.lock().expect("headers").clear();
    }

    /// A new session, which finds what earlier ones left.
    fn connect(&self) -> (Client, ConnectReport) {
        self.connect_with(3_600_000)
    }

    fn connect_with(&self, limit: u64) -> (Client, ConnectReport) {
        let mut limits = BudgetSet::new();
        limits
            .set(
                LimitName::McpCallLimitMs,
                Budget::Bounded(limit),
                Layer::Default,
            )
            .expect("limit");
        let client = Client::new(&limits);
        client.cache_tools_in(self.cache());
        let report = client
            .connect_all(std::slice::from_ref(&self.config))
            .expect("connected");
        (client, report)
    }

    /// A session that is expected to work.
    fn client(&self) -> Client {
        let (client, report) = self.connect();
        assert!(report.is_complete(), "{report:?}\n{}", self.log());
        client
    }

    fn cache(&self) -> camino::Utf8PathBuf {
        camino::Utf8PathBuf::from_path_buf(self.directory.path().join("cache")).expect("utf8")
    }

    /// Whether the server is remembered as one that takes no handshake.
    fn is_remembered(&self) -> bool {
        std::fs::read_dir(self.cache()).is_ok_and(|files| {
            files.map_while(std::result::Result::ok).any(|file| {
                file.path()
                    .extension()
                    .is_some_and(|end| end == "stateless")
            })
        })
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.directory.path().join("log")).unwrap_or_default()
    }

    fn messages(&self) -> Vec<Value> {
        self.log()
            .lines()
            .map(|line| serde_json::from_str(line).expect("a message"))
            .collect()
    }

    /// What the server was sent, by method, in order.
    fn methods(&self) -> Vec<String> {
        self.messages()
            .iter()
            .map(|message| message["method"].as_str().unwrap_or("-").to_owned())
            .collect()
    }

    fn received(&self, method: &str) -> Vec<Value> {
        self.messages()
            .into_iter()
            .filter(|message| message["method"] == method)
            .collect()
    }

    fn wait_for(&self, method: &str) -> Value {
        let started = Instant::now();
        loop {
            // The line may be half written.
            let line = self.log();
            let found = line
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find(|message| message["method"] == method);
            if let Some(message) = found {
                return message;
            }
            assert!(started.elapsed() < PATIENCE, "no {method}: {}", self.log());
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn folder(kind: &str) -> tempfile::TempDir {
    let directory = tempfile::tempdir().expect("temp dir");
    std::fs::write(directory.path().join("kind"), kind).expect("kind");
    directory
}

fn config(transport: Transport) -> ServerConfig {
    ServerConfig {
        name: "s".to_owned(),
        transport,
        enabled: true,
        required: false,
        startup_timeout_ms: 30_000,
        operation_timeout_ms: 30_000,
        restart_limit: 3,
        directory: None,
    }
}

/// Answers one HTTP request: with an event stream, or with a status and a
/// document when it is refused.
fn serve(mut stream: TcpStream, script: &Script, seen: &Mutex<Vec<(String, Headers)>>) {
    let mut reader = BufReader::new(stream.try_clone().expect("stream"));
    let mut headers = Headers::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let Some((name, value)) = line.trim().split_once(':') else {
            if line.trim().is_empty() {
                break;
            }
            continue;
        };
        headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
    }
    let length = headers["content-length"].parse().expect("length");
    let mut body = vec![0; length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let message = script.received(&String::from_utf8(body).expect("text"));
    let method = message["method"].as_str().unwrap_or_default().to_owned();
    seen.lock()
        .expect("headers")
        .push((method.clone(), headers.clone()));
    let refuse = |stream: &mut TcpStream, status: &str, body: &str| {
        let _ = stream.write_all(
            format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        );
    };
    let kind = script.kind();
    if message.get("id").is_none() {
        return refuse(&mut stream, "202 Accepted", "");
    }
    if kind == "down" {
        return refuse(&mut stream, "503 Service Unavailable", "");
    }
    if kind == "guarded" && headers.get("authorization").map(String::as_str) != Some("Bearer good")
    {
        return refuse(&mut stream, "401 Unauthorized", "");
    }
    // Something in front of the server that knows only requests with headers.
    if kind == "gateway" && !headers.contains_key("mcp-method") {
        return refuse(&mut stream, "400 Bad Request", "");
    }
    if !kind.starts_with("old") && method != "initialize" && kind != "both" {
        let params = &message["params"];
        let name = match method.as_str() {
            "tools/call" => params["name"].as_str(),
            "tasks/get" | "tasks/update" | "tasks/cancel" => params["taskId"].as_str(),
            _ => None,
        };
        // What cannot stand in a header comes encoded, here one name only.
        let name = name.map(|name| match name {
            "w\u{f6}rk" => "=?base64?d8O2cms=?=",
            name => name,
        });
        let header = |name: &str| headers.get(name).map(String::as_str);
        if header("mcp-protocol-version") != Some(REVISION)
            || header("mcp-method") != Some(method.as_str())
            || header("mcp-name") != name
            || header("mcp-session-id").is_some()
        {
            let refusal = json!({ "jsonrpc": "2.0", "id": message["id"], "error": {
                "code": -32020, "message": format!("the headers do not match: {headers:?}")
            } });
            return refuse(&mut stream, "400 Bad Request", &refusal.to_string());
        }
    }
    let probe = stream.try_clone().expect("stream");
    let stream = Mutex::new((stream, false));
    let say = |message: &Value| {
        let mut guard = stream.lock().expect("stream");
        let (stream, begun) = &mut *guard;
        let status = match message["error"]["code"].as_i64() {
            Some(-32601) => Some("404 Not Found"),
            Some(-32602 | -32600 | -32022..=-32020) => Some("400 Bad Request"),
            _ => None,
        };
        if let Some(status) = status.filter(|_| !kind.starts_with("old")) {
            *begun = true;
            return refuse(stream, status, &message.to_string());
        }
        let head =
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
        let head = if *begun { "" } else { head };
        *begun = true;
        // A comment keeps the stream open and says nothing.
        let _ = stream.write_all(format!("{head}:\n\ndata: {message}\n\n").as_bytes());
    };
    let gone = || {
        probe
            .set_read_timeout(Some(Duration::from_millis(10)))
            .expect("timeout");
        match (&probe).read(&mut [0]) {
            Ok(read) => read == 0,
            Err(error) => !matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
        }
    };
    script.answer(&message, &say, &gone);
    // One that says nothing keeps the client waiting, and does not hang up.
    while !stream.lock().expect("stream").1 && !gone() {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Runs one tool and returns its outcome with the lines that were passed on.
fn run(client: &Client, tool: &str) -> (Result<CallOutcome>, Vec<String>) {
    run_until(client, tool, &json!({}), &|| false)
}

fn run_until(
    client: &Client,
    tool: &str,
    arguments: &Value,
    cancelled: &dyn Fn() -> bool,
) -> (Result<CallOutcome>, Vec<String>) {
    let name = client
        .tools()
        .into_iter()
        .find(|known| known.server_tool == tool)
        .unwrap_or_else(|| panic!("no tool {tool}"))
        .name;
    let told = Mutex::new(Vec::new());
    let outcome = client.call_followed(&name, arguments, cancelled, &|line| {
        told.lock().expect("told").push(line.to_owned());
    });
    (outcome, told.into_inner().expect("told"))
}

fn text(client: &Client, tool: &str) -> String {
    run(client, tool).0.expect("the result").text
}

/// Both pages of a listing.
const LISTING: [&str; 2] = ["tools/list", "tools/list"];

#[test]
fn a_server_without_a_handshake_is_found_and_later_asked_for_its_tools_at_once() {
    let walk = ["initialize"; 4];
    let once = ["initialize"];
    let ask = ["server/discover"];
    // Which requests come before the listing in the first session.
    let over_stdio: [(&str, Vec<&str>); 5] = [
        ("new", once.to_vec()),
        ("hints", [&once[..], &ask].concat()),
        ("tells", [&once[..], &ask].concat()),
        ("other", [&once[..], &ask].concat()),
        ("terse", [&walk[..], &ask].concat()),
    ];
    let over_http: [(&str, Vec<&str>); 4] = [
        ("new", once.to_vec()),
        ("hints", [&once[..], &ask].concat()),
        // A refusal with a status was the end of it, so it is asked at once.
        ("terse", [&once[..], &ask].concat()),
        ("gateway", [&once[..], &ask].concat()),
    ];
    let servers = (over_stdio.into_iter())
        .map(|(kind, first)| (Server::stdio(kind), kind, first))
        .chain((over_http.into_iter()).map(|(kind, first)| (Server::http(kind), kind, first)));
    for (server, kind, first) in servers {
        let client = server.client();
        assert_eq!(server.methods(), [&first[..], &LISTING].concat(), "{kind}");
        let status = client.server("s").expect("status");
        assert_eq!(status.protocol_version.as_deref(), Some(REVISION));
        assert_eq!(status.restarts, 0);
        assert!(
            client
                .tools()
                .iter()
                .any(|tool| tool.server_tool == "second-page")
        );
        assert_eq!(text(&client, "plain"), "a plain result");
        drop(client);

        server.becomes(kind);
        let client = server.client();
        assert_eq!(server.methods(), LISTING, "{kind}");
        assert_eq!(text(&client, "plain"), "a plain result");
        assert_eq!(
            client
                .server("s")
                .expect("status")
                .protocol_version
                .as_deref(),
            Some(REVISION)
        );
    }
}

#[test]
fn a_server_that_takes_a_handshake_is_sent_nothing_else() {
    for kind in ["old", "old-quiet", "old-exits", "old-strict", "both"] {
        for server in Server::both(kind) {
            for _ in 0..2 {
                server.becomes(kind);
                let client = server.client();
                assert_eq!(text(&client, "plain"), "an old result");
                assert_eq!(
                    server.methods(),
                    [
                        "initialize",
                        "notifications/initialized",
                        "tools/list",
                        "tools/call"
                    ],
                    "{kind}"
                );
                for message in server.messages() {
                    assert!(!message.to_string().contains("io.modelcontextprotocol"));
                }
                for (method, headers) in server.headers.lock().expect("headers").iter() {
                    assert!(!headers.contains_key("mcp-method"), "{method}");
                }
                assert!(!server.is_remembered());
            }
        }
    }
    // One that refuses the newest revision is asked for older ones, as ever.
    let server = Server::stdio("old-picky");
    let client = server.client();
    let status = client.server("s").expect("status");
    assert_eq!(status.protocol_version.as_deref(), Some("2025-03-26"));
    assert_eq!(server.received("initialize").len(), 3);
    assert!(server.received("server/discover").is_empty());
}

#[test]
fn a_server_replaced_by_one_that_wants_a_handshake_is_offered_one_again() {
    for kind in ["old", "old-strict", "old-exits"] {
        for server in Server::both("new") {
            // Over HTTP there is no process to end.
            if kind == "old-exits" && !server.is_local() {
                continue;
            }
            drop(server.client());
            assert!(server.is_remembered());
            server.becomes(kind);
            let client = server.client();
            assert_eq!(text(&client, "plain"), "an old result");
            assert_eq!(
                server.methods()[..3],
                ["tools/list", "initialize", "notifications/initialized"],
                "{kind}"
            );
            assert!(!server.is_remembered());
            drop(client);

            server.becomes(kind);
            drop(server.client());
            assert_eq!(server.methods()[0], "initialize");
        }
    }
}

#[test]
fn a_replaced_server_that_stays_silent_costs_one_start_only() {
    for mut server in Server::both("new") {
        drop(server.client());
        server.becomes("old-quiet");
        let patient = server.config.clone();
        server.config.startup_timeout_ms = 1_000;
        server.config.operation_timeout_ms = 1_000;
        let (client, report) = server.connect();
        assert_eq!(report.failed.len(), 1, "{report:?}");
        assert_eq!(report.failed[0].error.code(), ErrorCode::Timeout);
        assert!(!server.is_remembered());
        drop(client);
        server.config = patient;
        assert_eq!(text(&server.client(), "plain"), "an old result");
    }
}

#[test]
fn a_server_out_of_reach_stays_remembered() {
    let server = Server::http("new");
    drop(server.client());
    server.becomes("down");
    let (_, report) = server.connect();
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert!(report.failed[0].error.message().contains("503"));
    // It was not offered a handshake either: it said nothing about that.
    assert_eq!(server.methods(), ["tools/list"]);
    assert!(server.is_remembered());
}

#[test]
fn an_error_of_an_older_server_s_own_never_runs_a_tool_twice() {
    for server in Server::both("old-numbers") {
        let client = server.client();
        let (outcome, _) = run_until(&client, "plain", &json!({}), &|| false);
        let said = match outcome {
            Ok(output) => output.text,
            Err(error) => error.to_string(),
        };
        assert!(said.contains("charged, then failed"), "{said}");
        assert_eq!(server.received("tools/call").len(), 1);
    }
}

#[test]
fn a_server_that_says_why_it_cannot_start_is_asked_nothing_more() {
    for server in Server::both("old-unset") {
        let (_, report) = server.connect();
        assert_eq!(report.failed.len(), 1, "{report:?}");
        assert!(server.received("server/discover").is_empty());
        if server.is_local() {
            let error = &report.failed[0].error;
            assert!(error.message().contains("GITHUB_TOKEN"), "{error}");
        }
    }
}

#[test]
fn a_server_that_answers_wrongly_or_not_at_all_ends_with_its_own_refusal() {
    for (kind, message) in [
        // It refuses the handshake, and is silent on the one question more.
        ("mute", "parameters are missing"),
        // It answers that, but does not speak the revision.
        ("liar", "parameters are missing"),
    ] {
        for server in Server::both(kind) {
            let started = Instant::now();
            let (_, report) = server.connect();
            assert_eq!(report.failed.len(), 1, "{report:?}");
            let error = &report.failed[0].error;
            let expected = if server.is_local() {
                message
            } else {
                "answered 400"
            };
            assert!(error.message().contains(expected), "{kind}: {error}");
            // It was asked once, and not waited for as long as for a start.
            assert_eq!(server.received("server/discover").len(), 1);
            assert!(server.received("tools/list").is_empty());
            assert!(started.elapsed() < Duration::from_secs(25));
            assert!(!server.is_remembered());
        }
    }
}

#[test]
fn a_server_that_ignores_the_handshake_is_given_up_after_one_timeout() {
    for mut server in Server::both("hang") {
        server.config.startup_timeout_ms = 1_000;
        let (_, report) = server.connect();
        assert_eq!(report.failed.len(), 1, "{report:?}");
        assert_eq!(report.failed[0].error.code(), ErrorCode::Timeout);
        // Whatever it was sent, that was one question and no second wait.
        assert!(server.methods().len() <= 1, "{:?}", server.methods());
    }
}

#[test]
fn a_server_that_does_not_name_its_answers_works_but_is_asked_each_time() {
    for server in Server::both("untyped") {
        for _ in 0..2 {
            server.becomes("untyped");
            assert_eq!(text(&server.client(), "plain"), "a plain result");
            assert_eq!(server.methods()[0], "initialize");
            assert!(!server.is_remembered());
        }
    }
}

#[test]
fn every_request_says_what_it_is_and_nothing_else_is_sent() {
    for server in Server::both("new") {
        let client = server.client();
        assert_eq!(text(&client, "w\u{f6}rk"), "a plain result");
        // A server may not ask in the middle of a call any more, and is not answered.
        assert_eq!(text(&client, "rude"), "went on");
        let messages = server.messages();
        assert_eq!(messages.len(), 5, "{messages:?}");
        for message in &messages[1..] {
            let meta = &message["params"]["_meta"];
            assert_eq!(meta["io.modelcontextprotocol/protocolVersion"], REVISION);
            assert_eq!(meta["io.modelcontextprotocol/clientInfo"]["name"], "rune");
            // Only a server of this machine may ask where the work is.
            let capabilities = &meta["io.modelcontextprotocol/clientCapabilities"];
            assert_eq!(capabilities["roots"].is_object(), server.is_local());
        }
        let calls = server.received("tools/call");
        assert_eq!(calls[0]["params"]["name"], "w\u{f6}rk");
        assert_eq!(calls[0]["params"]["_meta"]["progressToken"], calls[0]["id"]);
    }
}

#[test]
fn arguments_a_tool_marks_are_repeated_in_headers() {
    let remote = Server::http("new");
    let client = remote.client();
    run_until(&client, "marked", &json!({ "region": "a\nb" }), &|| false)
        .0
        .expect("called");
    let headers = remote.headers.lock().expect("headers").clone();
    let (_, sent) = headers.last().expect("the call");
    assert_eq!(sent["mcp-param-region"], "=?base64?YQpi?=");
    // One that marks them wrongly could not be called, and is not offered.
    let offered =
        |client: &Client| (client.tools().iter()).any(|tool| tool.server_tool == "marked-badly");
    assert!(!offered(&client));
    let warnings = client.server("s").expect("status").warnings;
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("marked-badly")),
        "{warnings:?}"
    );
    // Without headers the marks mean nothing.
    assert!(offered(&Server::stdio("new").client()));
}

#[test]
fn a_call_whose_headers_are_out_of_date_is_sent_again_after_a_new_listing() {
    let server = Server::http("new");
    let client = server.client();
    let (outcome, _) = run_until(&client, "moved", &json!({ "region": "eu" }), &|| false);
    assert_eq!(outcome.expect("called").text, "a plain result");
    assert_eq!(
        server.methods()[1..],
        [&LISTING[..], &["tools/call"], &LISTING, &["tools/call"]].concat()
    );
    let headers = server.headers.lock().expect("headers").clone();
    let calls: Vec<_> = (headers.iter())
        .filter(|(method, _)| method == "tools/call")
        .map(|(_, headers)| headers)
        .collect();
    assert_eq!(calls[0]["mcp-param-before"], "eu");
    assert_eq!(calls[1]["mcp-param-after"], "eu");
}

#[test]
fn a_server_replaced_during_a_session_is_found_by_the_next_call() {
    let server = Server::http("old");
    let client = server.client();
    assert_eq!(text(&client, "plain"), "an old result");
    server.becomes("new");
    // The call was refused unread, so it is sent again the new way.
    assert_eq!(text(&client, "plain"), "a plain result");
    assert_eq!(
        client
            .server("s")
            .expect("status")
            .protocol_version
            .as_deref(),
        Some(REVISION)
    );
}

#[test]
fn a_question_before_a_call_runs_is_answered_with_the_state_given_back() {
    let server = Server::stdio("new");
    let client = server.client();
    assert_eq!(
        text(&client, "asks"),
        "told the folder: true, state: \"opaque \u{e4}\""
    );
    let calls = server.received("tools/call");
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0]["id"], calls[1]["id"]);
    assert_eq!(
        calls[0]["params"]["arguments"],
        calls[1]["params"]["arguments"]
    );
    assert_eq!(calls[1]["params"]["_meta"]["progressToken"], calls[1]["id"]);
    for server in Server::both("new") {
        // One that asks for nothing is only asked again.
        assert_eq!(text(&server.client(), "later"), "a plain result");
        let calls = server.received("tools/call");
        assert_eq!(calls[1]["params"]["requestState"], "busy");
        assert!(calls[1]["params"].get("inputResponses").is_none());
    }
}

#[test]
fn what_cannot_be_answered_or_understood_fails_the_call_and_not_the_server() {
    for server in Server::both("new") {
        let client = server.client();
        let mut cases = vec![
            ("asks-more", ErrorCode::Unsupported, "elicitation/create"),
            (
                "asks-for-ever",
                ErrorCode::ProtocolViolation,
                "input_required",
            ),
            ("odd", ErrorCode::ProtocolViolation, "riddle"),
            (
                "needs",
                ErrorCode::Unsupported,
                "a form to fill in is needed",
            ),
            // This code is no rejected credential here.
            (
                "expired",
                ErrorCode::RequestRejected,
                "one of our own codes",
            ),
        ];
        if !server.is_local() {
            // A remote server is not told the folder.
            cases.push(("asks", ErrorCode::Unsupported, "roots/list"));
        }
        for (tool, code, words) in cases {
            let error = run(&client, tool).0.expect_err("an error");
            assert_eq!(error.code(), code, "{tool}: {error}");
            assert!(error.message().contains(words), "{tool}: {error}");
        }
        assert_eq!(text(&client, "plain"), "a plain result");
        assert_eq!(server.received("tools/list").len(), 2);
        // The first call and at most eight answers.
        let calls = server.received("tools/call");
        let of = |tool: &str| {
            (calls.iter())
                .filter(|call| call["params"]["name"] == tool)
                .count()
        };
        assert_eq!((of("asks-for-ever"), of("asks-more"), of("odd")), (9, 1, 1));
    }
}

#[test]
fn progress_is_passed_on() {
    for server in Server::both("new") {
        let (outcome, told) = run(&server.client(), "steps");
        assert_eq!(outcome.expect("the result").text, "read all");
        assert_eq!(told.first().expect("a line"), "1 of 3: Reading");
    }
}

#[test]
fn a_call_that_is_given_up_is_ended_the_way_its_transport_has() {
    let local = Server::stdio("new");
    let client = local.client();
    let called = || !local.received("tools/call").is_empty();
    let error = run_until(&client, "silent", &json!({}), &called).0;
    assert_eq!(error.expect_err("given up").code(), ErrorCode::Cancelled);
    let notice = local.wait_for("notifications/cancelled");
    assert_eq!(
        notice["params"]["requestId"],
        local.wait_for("tools/call")["id"]
    );
    assert_eq!(text(&client, "plain"), "a plain result");

    // Over HTTP a closed connection says it, whether the user or time ended it.
    for by_time in [false, true] {
        let mut remote = Server::http("new");
        if by_time {
            remote.config.operation_timeout_ms = 2_000;
        }
        let client = remote.client();
        let called = || !by_time && !remote.received("tools/call").is_empty();
        let error = run_until(&client, "silent", &json!({}), &called)
            .0
            .expect_err("given up");
        let code = if by_time {
            ErrorCode::Timeout
        } else {
            ErrorCode::Cancelled
        };
        assert_eq!(error.code(), code, "{error}");
        // Long before the connection would have ended by itself.
        let started = Instant::now();
        assert_eq!(
            remote.wait_for("gone")["id"],
            remote.wait_for("tools/call")["id"]
        );
        assert!(by_time || started.elapsed() < Duration::from_secs(20));
        assert!(remote.received("notifications/cancelled").is_empty());
        assert_eq!(text(&client, "plain"), "a plain result");
    }
}

#[test]
fn a_job_says_itself_how_it_ended() {
    for server in Server::both("new") {
        let client = server.client();
        let (outcome, told) = run(&client, "job");
        let outcome = outcome.expect("the result");
        assert_eq!(outcome.text, "the job's result");
        assert!(!outcome.is_error);
        assert_eq!(told, ["queued", "part 1 of 2", "part 2 of 2"]);
        assert_eq!(server.received("tasks/get").len(), 2);
        assert!(server.received("tasks/result").is_empty());
        let call = server.wait_for("tools/call");
        assert!(call["params"].get("task").is_none(), "{call}");

        // One that is done at once is not waited for.
        assert_eq!(text(&client, "job-done"), "the job's result");
        assert_eq!(server.received("tasks/get").len(), 3);

        let failed = run(&client, "job-fails").0.expect("a result");
        assert!(failed.is_error);
        assert_eq!(failed.text, "the build broke");
        let error = run(&client, "job-breaks").0.expect_err("an error");
        assert_eq!(error.message(), "the tool threw");
        for (tool, words) in [
            ("job-forgotten", "Task not found"),
            ("job-ends-somehow", "not how"),
        ] {
            let error = run(&client, tool).0.expect_err("lost");
            assert!(error.message().contains("lost the job"), "{error}");
            assert!(error.message().contains(words), "{error}");
        }
        assert!(server.received("tasks/cancel").is_empty());
    }
}

#[test]
fn a_job_that_asks_is_answered_once_or_ended() {
    let local = Server::stdio("new");
    let client = local.client();
    assert_eq!(text(&client, "job-asks"), "told the folder: true");
    assert_eq!(local.received("tasks/update").len(), 1);
    for (server, tool, words) in [
        (Server::stdio("new"), "job-asks-more", "elicitation/create"),
        (Server::http("new"), "job-asks-more", "elicitation/create"),
        (Server::http("new"), "job-asks", "roots/list"),
    ] {
        let client = server.client();
        let error = run(&client, tool).0.expect_err("no answer");
        assert_eq!(error.code(), ErrorCode::Unsupported, "{error}");
        assert!(error.message().contains(words), "{error}");
        server.wait_for("tasks/cancel");
        assert!(server.received("tasks/update").is_empty());
        assert_eq!(text(&client, "plain"), "a plain result");
    }
}

#[test]
fn a_job_is_ended_at_the_server_when_it_is_given_up() {
    for server in Server::both("new") {
        let client = server.client();
        let looked = || !server.received("tasks/get").is_empty();
        let error = run_until(&client, "job-for-ever", &json!({}), &looked).0;
        assert_eq!(error.expect_err("given up").code(), ErrorCode::Cancelled);
        let cancel = server.wait_for("tasks/cancel");
        assert_eq!(cancel["params"]["taskId"], "job-for-ever#1");
        assert!(server.received("notifications/cancelled").is_empty());
        // The server goes on, and is not started anew.
        assert_eq!(text(&client, "plain"), "a plain result");
        assert_eq!(server.received("tools/list").len(), 2);
    }
    for mut server in Server::both("new") {
        server.config.operation_timeout_ms = 2_000;
        let (client, _) = server.connect_with(2_500);
        let error = run(&client, "job-for-ever").0.expect_err("given up");
        assert_eq!(error.code(), ErrorCode::Timeout, "{error}");
        server.wait_for("tasks/cancel");
    }
}

/// A login whose first token has expired.
#[derive(Debug, Default)]
struct Login {
    fresh: AtomicBool,
    refreshed: AtomicUsize,
}

impl Authorizer for Login {
    fn token(&self) -> Option<String> {
        let fresh = self.fresh.load(Ordering::SeqCst);
        Some(if fresh { "good" } else { "expired" }.to_owned())
    }

    fn refresh(&self) -> bool {
        self.refreshed.fetch_add(1, Ordering::SeqCst);
        self.fresh.store(true, Ordering::SeqCst);
        true
    }
}

#[test]
fn a_login_works_as_before_and_its_lack_says_nothing_of_the_revision() {
    let server = Server::http("new");
    drop(server.client());
    server.becomes("guarded");
    let (client, report) = server.connect();
    assert_eq!(
        report.failed[0].error.code(),
        ErrorCode::AuthenticationRequired,
        "{report:?}"
    );
    assert!(client.server("s").expect("status").needs_login);
    assert!(server.received("initialize").is_empty());
    assert!(server.is_remembered());
    drop(client);

    let login = Arc::new(Login::default());
    let client = Client::new(&BudgetSet::new());
    let authorizer: Arc<dyn Authorizer> = login.clone();
    client.authorize_with("s", authorizer);
    let report = client
        .connect_all(std::slice::from_ref(&server.config))
        .expect("connected");
    assert!(report.is_complete(), "{report:?}");
    assert_eq!(text(&client, "plain"), "a plain result");
    assert_eq!(login.refreshed.load(Ordering::SeqCst), 1);
}

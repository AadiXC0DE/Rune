// Integration tests assert by panicking.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! End-to-end tests for the protocol server.
//!
//! A real server runs on its own thread against a real HTTP endpoint, and a
//! client drives it over a socket pair. The property most often under test is
//! that a second prompt arriving during a live turn is admitted rather than
//! refused, so the client sends frames while a turn is genuinely in flight.
//!
//! The socket is a TCP connection on the loopback address, which every
//! platform has; the tests that start a stdio MCP server use a shell script
//! and run on Unix only.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use camino::Utf8PathBuf;
use rune_acp::jsonrpc::MAX_FRAME_BYTES;
use rune_acp::server::{Dialect, PROTOCOL_VERSION, Server, ServerConfig};
use rune_core::budget::{Budget, BudgetSet, LimitName};
use rune_core::config::{Layer, PermissionMode};
use rune_core::paths::Paths;
use rune_net::transport::Endpoint;
use rune_testkit::{MockEndpoint, Script};
use serde_json::{Value, json};

/// Time a test waits for a frame before failing, so a defect reports rather
/// than hangs.
const FRAME_TIMEOUT: Duration = Duration::from_secs(30);

/// Returns the two ends of a connected loopback socket: the server's, then the
/// client's.
fn socket_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback listener");
    let client = TcpStream::connect(listener.local_addr().expect("address")).expect("connect");
    let (server, _) = listener.accept().expect("accept");
    (server, client)
}

/// Builds a state layout rooted at a temporary directory.
fn paths_for(root: &Path) -> Paths {
    let base = |name: &str| {
        Utf8PathBuf::from_path_buf(root.join(name)).expect("the fixture path is UTF-8")
    };
    Paths {
        config_root: base("config"),
        state_root: base("state"),
        data_root: base("data"),
    }
}

/// How the client answers an approval request.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Approval {
    /// Approve this call only.
    Once,
    /// Approve every call for the rest of the session.
    Always,
    /// Refuse the call.
    Refuse,
    /// Leave the request unanswered, so the turn stays blocked on it.
    Ignore,
}

/// A client driving the server over a socket.
struct Client {
    to_server: TcpStream,
    from_server: BufReader<TcpStream>,
    /// Responses that arrived before the test asked for them.
    responses: Vec<Value>,
    /// The order response identifiers were answered in.
    order: Vec<i64>,
    /// Every notification received.
    notifications: Vec<Value>,
    /// Every error response received.
    errors: Vec<Value>,
    /// Every approval request received.
    approvals: Vec<Value>,
    /// How to answer the next approval request.
    approval: Approval,
    /// Every host tool call received.
    tool_calls: Vec<Value>,
    /// The result to answer a host tool call with; none leaves it unanswered.
    tool_answer: Option<Value>,
    /// A file the client writes when a host tool is called.
    tool_writes: Option<std::path::PathBuf>,
}

impl Client {
    fn new(stream: TcpStream) -> Self {
        let to_server = stream.try_clone().expect("clone");
        Self {
            to_server,
            from_server: BufReader::new(stream),
            responses: Vec::new(),
            order: Vec::new(),
            notifications: Vec::new(),
            errors: Vec::new(),
            approvals: Vec::new(),
            approval: Approval::Once,
            tool_calls: Vec::new(),
            tool_answer: Some(json!({"content": [{"type": "text", "text": "host says hi"}]})),
            tool_writes: None,
        }
    }

    /// Writes one frame.
    fn send(&mut self, frame: &Value) {
        writeln!(self.to_server, "{frame}").expect("write a frame");
        self.to_server.flush().expect("flush a frame");
    }

    /// Sends a request.
    fn request(&mut self, id: i64, method: &str, params: &Value) {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
    }

    /// Sends a notification.
    fn notify(&mut self, method: &str, params: &Value) {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// Reads one frame, answering any approval request the server issues.
    ///
    /// Answering here rather than in the test body is what keeps a turn from
    /// blocking while the test waits for an unrelated frame.
    fn next_frame(&mut self) -> Value {
        let deadline = Instant::now().checked_add(FRAME_TIMEOUT);
        loop {
            let expired = deadline.is_none_or(|deadline| Instant::now() >= deadline);
            assert!(
                !expired,
                "the server sent no frame within {FRAME_TIMEOUT:?}"
            );
            let mut line = String::new();
            match self.from_server.read_line(&mut line) {
                Ok(0) => panic!("the server closed the connection"),
                Ok(_) => {}
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(err) => panic!("could not read a frame: {err}"),
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let frame: Value = serde_json::from_str(trimmed).unwrap_or_else(|err| {
                panic!("the server wrote a non-frame line `{trimmed}`: {err}")
            });
            if let Some(answer) = self.answer_for(&frame) {
                self.send(&answer);
                continue;
            }
            return frame;
        }
    }

    /// Returns the answer to send for an incoming approval request.
    fn answer_for(&mut self, frame: &Value) -> Option<Value> {
        if frame.get("method").and_then(Value::as_str) == Some("_rune/tool/call") {
            self.tool_calls.push(frame.clone());
            let id = frame.get("id").cloned().expect("the request carries an id");
            if let Some(path) = &self.tool_writes {
                std::fs::write(path, "written by the client").expect("write");
            }
            let result = self.tool_answer.clone()?;
            return Some(json!({"jsonrpc": "2.0", "id": id, "result": result}));
        }
        if frame.get("method").and_then(Value::as_str) != Some("session/request_permission") {
            return None;
        }
        let id = frame.get("id").cloned().expect("the request carries an id");
        let option = match self.approval {
            Approval::Once => "allow_once",
            Approval::Always => "allow_always",
            Approval::Refuse => "reject_once",
            Approval::Ignore => return None,
        };
        self.approvals.push(frame.clone());
        Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {"outcome": {"outcome": "selected", "optionId": option}},
        }))
    }

    /// Files an incoming frame.
    fn record(&mut self, frame: Value) {
        if frame.get("method").is_none() {
            if frame.get("error").is_some_and(|error| !error.is_null()) {
                self.errors.push(frame.clone());
            }
            if let Some(id) = frame.get("id").and_then(Value::as_i64) {
                self.order.push(id);
            }
            self.responses.push(frame);
            return;
        }
        self.notifications.push(frame);
    }

    /// Reads until the response with a given identifier arrives.
    fn response(&mut self, id: i64) -> Value {
        if let Some(index) = self
            .responses
            .iter()
            .position(|frame| frame.get("id").and_then(Value::as_i64) == Some(id))
        {
            return self.responses.remove(index);
        }
        loop {
            let frame = self.next_frame();
            let matches = frame.get("id").and_then(Value::as_i64) == Some(id);
            self.record(frame.clone());
            if matches {
                return frame;
            }
        }
    }

    /// Sends a request and waits for its response.
    fn call(&mut self, id: i64, method: &str, params: &Value) -> Value {
        self.request(id, method, params);
        self.response(id)
    }

    /// Reads until one notification satisfies a predicate, returning it.
    fn update_until(&mut self, predicate: impl Fn(&Value) -> bool) -> Value {
        if let Some(found) = self.notifications.iter().find(|frame| predicate(frame)) {
            return found.clone();
        }
        loop {
            let frame = self.next_frame();
            if frame.get("method").is_none() {
                self.record(frame);
                continue;
            }
            let matches = predicate(&frame);
            self.record(frame.clone());
            if matches {
                return frame;
            }
        }
    }

    /// Reads until the server asks the client to approve a tool call.
    fn await_permission_request(&mut self) -> Value {
        self.update_until(|frame| {
            frame.get("method").and_then(Value::as_str) == Some("session/request_permission")
        })
    }

    /// Reads until a prompt of the given text is acknowledged.
    ///
    /// The acknowledgement is written before the turn reaches the model, so once
    /// it arrives the turn is provably in flight.
    fn await_acknowledgement(&mut self, text: &str) -> Value {
        self.update_until(|frame| {
            is_update(frame, "user_message_chunk")
                && frame["params"]["update"]["content"]["text"] == text
        })
    }

    /// Returns every update received whose sessionUpdate tag matches.
    fn updates(&self, tag: &str) -> Vec<Value> {
        self.notifications
            .iter()
            .filter(|frame| is_update(frame, tag))
            .cloned()
            .collect()
    }
}

/// Builds the prompt params for one user message.
fn prompt(session: &str, text: &str) -> Value {
    json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]})
}

/// Returns true when a frame is a session update carrying a given tag.
fn is_update(frame: &Value, tag: &str) -> bool {
    frame.get("method").and_then(Value::as_str) == Some("session/update")
        && frame["params"]["update"]["sessionUpdate"] == tag
}

/// A server running on its own thread with a client attached.
struct Harness {
    client: Option<Client>,
    join: Option<std::thread::JoinHandle<()>>,
    /// Held so the endpoint outlives every turn.
    mock: MockEndpoint,
    /// Where the server writes its diagnostics.
    log_file: Utf8PathBuf,
    /// Held so the fixture directory outlives the server.
    root: tempfile::TempDir,
}

impl Harness {
    /// Starts a server against a scripted endpoint.
    fn start(scripts: Vec<Script>, mode: PermissionMode) -> Self {
        Self::start_with(scripts, mode, BudgetSet::new(), Vec::new())
    }

    /// Starts a server with explicit limits, rules, and fixture files.
    fn start_with(
        scripts: Vec<Script>,
        mode: PermissionMode,
        limits: BudgetSet,
        files: Vec<(&str, &str)>,
    ) -> Self {
        Self::start_dialect(scripts, mode, limits, files, Dialect::ChatCompletions)
    }

    fn start_dialect(
        scripts: Vec<Script>,
        mode: PermissionMode,
        limits: BudgetSet,
        files: Vec<(&str, &str)>,
        dialect: Dialect,
    ) -> Self {
        Self::start_windowed(scripts, mode, limits, files, dialect, None)
    }

    /// Starts a server whose model has the given context window.
    fn start_windowed(
        scripts: Vec<Script>,
        mode: PermissionMode,
        limits: BudgetSet,
        files: Vec<(&str, &str)>,
        dialect: Dialect,
        window: Option<u64>,
    ) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let workspace =
            Utf8PathBuf::from_path_buf(root.path().join("workspace")).expect("utf8 workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        for (name, contents) in files {
            std::fs::write(workspace.join(name), contents).expect("fixture file");
        }

        let mock = MockEndpoint::start(scripts);
        let log_file =
            Utf8PathBuf::from_path_buf(root.path().join("diagnostics.log")).expect("utf8 log path");
        let config = ServerConfig::new(
            paths_for(root.path()),
            workspace,
            Endpoint::new(mock.base_url(), "test-key"),
            "test/model",
        )
        .expect("config")
        .with_dialect(dialect)
        .with_mode(mode)
        .with_limits(limits)
        .expect("limits")
        .with_log_file(Some(log_file.clone()));
        let config = match window {
            Some(tokens) => config.with_context_window(tokens),
            None => config,
        };

        let (server_side, client_side) = socket_pair();
        let output = server_side.try_clone().expect("clone");
        let server = Arc::new(Server::new(config, output).expect("server"));
        let join = std::thread::spawn(move || {
            let _ = server.run(BufReader::new(server_side));
        });

        Self {
            client: Some(Client::new(client_side)),
            join: Some(join),
            mock,
            log_file,
            root,
        }
    }

    /// Returns the diagnostics the server has written so far.
    fn logs(&self) -> String {
        std::fs::read_to_string(&self.log_file).unwrap_or_default()
    }

    /// Returns the client.
    fn client(&mut self) -> &mut Client {
        self.client.as_mut().expect("client")
    }

    /// Establishes protocol compatibility for this connection.
    fn initialize(&mut self, id: i64) {
        let response = self.client().call(
            id,
            "initialize",
            &json!({
                "protocolVersion": PROTOCOL_VERSION,
                "clientCapabilities": {},
                "clientInfo": {"name": "test", "version": "0"},
            }),
        );
        assert_eq!(response["result"]["protocolVersion"], PROTOCOL_VERSION);
    }

    /// Initializes the connection and opens a session, returning its identifier.
    fn open_session(&mut self) -> String {
        self.initialize(1);
        let workspace = self.root.path().join("workspace");
        let response = self.client().call(
            2,
            "session/new",
            &json!({"cwd": workspace, "mcpServers": []}),
        );
        response["result"]["sessionId"]
            .as_str()
            .expect("a session id")
            .to_owned()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Some(client) = self.client.take() {
            let _ = client.to_server.shutdown(std::net::Shutdown::Both);
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn stdio_server(log: &Path, greeting: &str) -> Value {
    json!({
        "name": "fixture",
        "command": "/bin/sh",
        "args": [concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/stdio_mcp.sh"), log, "--fixture"],
        "env": [{"name": "ACP_MCP_GREETING", "value": greeting}],
    })
}

#[cfg(unix)]
fn assert_mcp_stopped(log: &Path) {
    let pid = std::fs::read_to_string(log.with_extension("pid")).expect("fixture PID");
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(3))
        .expect("deadline");
    while std::process::Command::new("/bin/kill")
        .args(["-0", pid.trim()])
        .stderr(std::process::Stdio::null())
        .status()
        .expect("check child")
        .success()
    {
        assert!(
            Instant::now() < deadline,
            "MCP child still running after close"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_malformed_text_block_rejects_the_entire_prompt_and_the_connection_survives() {
    let mut harness = Harness::start(vec![Script::text("accepted")], PermissionMode::Auto);
    let session = harness.open_session();
    let response = harness.client().call(
        3,
        "session/prompt",
        &json!({
            "sessionId": session,
            "prompt": [{"type": "text", "text": "must not be submitted"}, {"type": "text"}],
        }),
    );
    assert_eq!(response["error"]["code"], rune_acp::jsonrpc::INVALID_PARAMS);
    assert!(
        response["error"]["message"]
            .as_str()
            .expect("error message")
            .contains("prompt[1].text")
    );
    assert_eq!(harness.mock.request_count(), 0);
    assert!(harness.client().updates("user_message_chunk").is_empty());

    let response = harness
        .client()
        .call(4, "session/prompt", &prompt(&session, "valid prompt"));
    assert_eq!(response["result"]["stopReason"], "end_turn");
    assert_eq!(harness.mock.request_count(), 1);
    let body = harness.mock.last_body().expect("provider request");
    let user_messages: Vec<_> = body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter(|message| message["role"] == "user")
        .collect();
    assert_eq!(user_messages.len(), 1);
    assert_eq!(user_messages[0]["content"], "valid prompt");
}

// Real 1x1 GIFs with different palettes, carried unchanged through ACP and HTTP.
const IMAGE_2: &str = "R0lGODlhAQABAIAAAP8AAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";
const IMAGE: &str = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";

fn image_block() -> Value {
    json!({"type": "image", "mimeType": "image/gif", "data": IMAGE})
}

#[test]
fn advertised_images_reach_the_selected_model_in_every_acp_dialect() {
    for dialect in [
        Dialect::ChatCompletions,
        Dialect::Responses,
        Dialect::ChatGpt,
        Dialect::Anthropic,
        Dialect::Gemini,
    ] {
        let script = match dialect {
            Dialect::ChatCompletions => Script::text("seen"),
            Dialect::Responses | Dialect::ChatGpt => Script::Frames(vec![
                r#"{"type":"response.output_text.delta","output_index":0,"item_id":"m","delta":"seen"}"#.to_owned(),
                r#"{"type":"response.completed","response":{"status":"completed","output":[]}}"#.to_owned(),
            ]),
            Dialect::Anthropic => Script::Frames(vec![
                r#"{"type":"message_start","message":{"id":"msg","usage":{"input_tokens":10}}}"#.to_owned(),
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#.to_owned(),
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"seen"}}"#.to_owned(),
                r#"{"type":"content_block_stop","index":0}"#.to_owned(),
                r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#.to_owned(),
                r#"{"type":"message_stop"}"#.to_owned(),
            ]),
            Dialect::Gemini => Script::Frames(vec![r#"{"candidates":[{"content":{"parts":[{"text":"seen"}]},"finishReason":"STOP"}]}"#.to_owned()]),
        };
        let mut harness = Harness::start_dialect(
            vec![script],
            PermissionMode::Auto,
            BudgetSet::new(),
            Vec::new(),
            dialect,
        );
        let session = harness.open_session();
        let initialization = harness
            .client()
            .responses
            .iter()
            .find(|response| response["id"] == 1)
            .expect("initialize response");
        assert_eq!(
            initialization["result"]["agentCapabilities"]["promptCapabilities"]["image"],
            true
        );
        let selected = "fixture-image-model";
        let response = harness.client().call(
            3,
            "session/set_config_option",
            &json!({"sessionId": session, "configId": "model", "value": selected}),
        );
        assert!(response.get("error").is_none(), "{response}");
        // Mix two images and text to prove block ordering and distinct references.
        let response = harness.client().call(4, "session/prompt", &json!({"sessionId": session, "prompt": [image_block(), {"type": "text", "text": "compare"}, {"type": "image", "mimeType": "image/gif", "data": IMAGE_2}]}));
        assert_eq!(
            response["result"]["stopReason"], "end_turn",
            "{dialect:?}: {response}"
        );
        let body = harness.mock.last_body().expect("request body");
        if dialect == Dialect::Gemini {
            assert_eq!(
                harness.mock.last_path().expect("model request target"),
                format!("/v1/models/{selected}:streamGenerateContent?alt=sse")
            );
        } else {
            assert_eq!(body["model"], selected);
        }
        let messages = match dialect {
            Dialect::Responses | Dialect::ChatGpt => &body["input"],
            Dialect::Gemini => &body["contents"],
            _ => &body["messages"],
        };
        let user = messages
            .as_array()
            .expect("messages")
            .iter()
            .find(|message| message["role"] == "user")
            .expect("user message");
        let content = if dialect == Dialect::Gemini {
            &user["parts"]
        } else {
            &user["content"]
        };
        assert_eq!(content.as_array().expect("parts").len(), 3);
        assert_eq!(content[1]["text"], "compare");
        for (index, image) in [(0, IMAGE), (2, IMAGE_2)] {
            match dialect {
                Dialect::ChatCompletions => assert_eq!(
                    content[index]["image_url"]["url"],
                    format!("data:image/gif;base64,{image}")
                ),
                Dialect::Responses | Dialect::ChatGpt => assert_eq!(
                    content[index]["image_url"],
                    format!("data:image/gif;base64,{image}")
                ),
                Dialect::Anthropic => assert_eq!(
                    content[index]["source"],
                    json!({"type": "base64", "media_type": "image/gif", "data": image})
                ),
                Dialect::Gemini => assert_eq!(
                    content[index]["inlineData"],
                    json!({"mimeType": "image/gif", "data": image})
                ),
            }
        }
        assert!(!body.to_string().contains("image-ref:"));
    }
}

#[test]
fn images_stay_in_the_conversation_for_later_prompts_but_never_reach_the_log() {
    let mut harness = Harness::start(
        vec![
            Script::tool_call("read", "read_file", r#"{"path":"image.txt"}"#),
            Script::text("seen"),
            Script::text("next"),
        ],
        PermissionMode::Auto,
    );
    std::fs::write(harness.root.path().join("workspace/image.txt"), "fixture").expect("file");
    let session = harness.open_session();
    harness.mock.fail_first(1);
    let response = harness.client().call(
        3,
        "session/prompt",
        &json!({"sessionId": session, "prompt": [image_block()]}),
    );
    assert_eq!(response["result"]["stopReason"], "end_turn");
    assert_eq!(harness.mock.request_count(), 3);
    let body = harness.mock.last_body().expect("tool follow-up request");
    let user = body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .find(|message| message["role"] == "user")
        .expect("user message");
    let image_part = user["content"]
        .as_array()
        .expect("user content")
        .iter()
        .find(|part| part["type"] == "image_url")
        .expect("the image");
    assert_eq!(
        image_part["image_url"]["url"],
        format!("data:image/gif;base64,{IMAGE}")
    );
    let before = body["messages"].as_array().expect("messages").clone();
    let response = harness
        .client()
        .call(4, "session/prompt", &prompt(&session, "next"));
    assert_eq!(response["result"]["stopReason"], "end_turn");
    // The next prompt sends the conversation as it was, image included, and
    // appends to it: removing the image would change bytes the earlier
    // request sent, which a prompt cache charges for again.
    let body = harness.mock.last_body().expect("next request");
    let after = body["messages"].as_array().expect("messages");
    assert!(after.len() > before.len(), "{body}");
    assert_eq!(&after[..before.len()], before.as_slice());
    let body = body.to_string();
    assert!(body.contains(IMAGE));
    assert!(!body.contains("image-ref:"));
    // Reopen from disk as well, proving persisted history has no image payload.
    assert!(
        harness
            .client()
            .call(5, "session/close", &json!({"sessionId": session}))
            .get("error")
            .is_none()
    );
    assert!(
        harness
            .client()
            .call(6, "session/load", &json!({"sessionId": session}))
            .get("error")
            .is_none()
    );
    let response = harness
        .client()
        .call(7, "session/prompt", &prompt(&session, "after load"));
    assert_eq!(response["result"]["stopReason"], "end_turn");
    let body = harness
        .mock
        .last_body()
        .expect("loaded request")
        .to_string();
    assert!(!body.contains(IMAGE));
    assert!(!body.contains("image-ref:"));
}

/// A text reply with no usage frame.
fn text_without_usage(answer: &str) -> Script {
    match Script::text(answer) {
        Script::Frames(frames) => Script::Frames(
            frames
                .into_iter()
                .filter(|frame| !frame.contains("\"usage\""))
                .collect(),
        ),
        status @ Script::Status { .. } => status,
    }
}

#[test]
fn a_long_prompt_turn_compacts() {
    let mut limits = BudgetSet::new();
    // Keep only the newest exchange, so the third prompt's request can drop
    // the first exchange.
    limits
        .set(
            LimitName::CompactionKeepTokens,
            Budget::Bounded(0),
            Layer::User,
        )
        .expect("tail budget");
    // Replies report no usage, so the estimate counts request bytes, which is
    // what the padding below is sized for.
    let mut harness = Harness::start_windowed(
        vec![
            text_without_usage("first answer"),
            text_without_usage("second answer"),
            text_without_usage(
                "## Goal\n- answer the questions\n## Constraints\n- none\n## Decisions\n- none\n## State\n### Done\n- the user asked two questions; both were answered in full\n### In progress\n- none\n### Blocked\n- none\n## Next steps\n- answer the next question\n## Files that matter\n- none\n## Facts to keep\n- none",
            ),
            text_without_usage("third answer"),
        ],
        PermissionMode::Auto,
        limits,
        Vec::new(),
        Dialect::ChatCompletions,
        Some(WINDOW),
    );
    // A client that shows that a summary is written, which can take a while.
    harness.client().call(
        1,
        "initialize",
        &json!({
            "protocolVersion": PROTOCOL_VERSION,
            "clientCapabilities": {"session": {"compaction": {}}},
        }),
    );
    let cwd = harness.root.path().join("workspace");
    let opened = harness
        .client()
        .call(2, "session/new", &json!({"cwd": cwd, "mcpServers": []}));
    let session = opened["result"]["sessionId"]
        .as_str()
        .expect("id")
        .to_owned();
    let padding = "first question padding ".repeat(300);
    for (id, prompt_text) in [(3, padding.as_str()), (4, "second question")] {
        let response = harness
            .client()
            .call(id, "session/prompt", &prompt(&session, prompt_text));
        assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    }
    // The first two requests stay under 80% of the window; the third prompt's own text lifts
    // it past 80% of the window, and dropping the first prompt brings it back.
    let third = format!("third question {}", "third padding ".repeat(300));
    let response = harness.client().call(
        5,
        "session/prompt",
        &json!({"sessionId": session, "prompt": [{"type": "text", "text": third}, image_block()]}),
    );
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    assert_eq!(harness.mock.request_count(), 4);
    let told: Vec<Value> = harness
        .client()
        .updates("compaction_update")
        .iter()
        .map(|frame| frame["params"]["update"].clone())
        .collect();
    assert_eq!(told.len(), 2, "{told:#?}");
    assert_eq!(told[0]["status"], "in_progress");
    assert_eq!(told[1]["status"], "completed");
    assert_eq!(told[0]["compactionId"], told[1]["compactionId"]);
    let body = harness
        .mock
        .last_body()
        .expect("request after compaction")
        .to_string();
    assert!(body.contains("<conversation-checkpoint>"), "{body}");
    // The first prompt is carried into the checkpoint, cut, never whole.
    assert!(body.contains("<user-messages>"), "{body}");
    assert!(body.contains("characters left out; "), "{body}");
    assert!(!body.contains(padding.as_str()), "{body}");
    assert!(body.contains("third padding"), "{body}");
    // The image belongs to the prompt that survived the cut, at its new position.
    assert!(body.contains(IMAGE), "{body}");
}

/// Context window of the compaction test's model, in tokens.
const WINDOW: u64 = 7_000;

#[test]
fn malformed_image_blocks_reject_the_whole_prompt_before_provider_or_session_changes() {
    let mut harness = Harness::start(vec![Script::text("valid")], PermissionMode::Auto);
    let session = harness.open_session();
    for (index, block) in [
        json!({"type": "image", "mimeType": "image/png"}),
        json!({"type": "image", "data": IMAGE}),
        json!({"type": "image", "mimeType": "image/png", "data": 42}),
        json!({"type": "image", "mimeType": "text/plain", "data": IMAGE}),
        json!({"type": "image", "mimeType": "image/png", "data": "invalid!"}),
    ]
    .into_iter()
    .enumerate()
    {
        let response = harness.client().call(10_i64.saturating_add(i64::try_from(index).expect("fixture index")), "session/prompt", &json!({"sessionId": session, "prompt": [{"type": "text", "text": "must not reach model"}, block]}));
        assert_eq!(response["error"]["code"], rune_acp::jsonrpc::INVALID_PARAMS);
        assert_eq!(response["error"]["data"]["code"], "invalid_field");
    }
    assert_eq!(harness.mock.request_count(), 0);
    assert!(harness.client().updates("user_message_chunk").is_empty());
    let response = harness
        .client()
        .call(20, "session/prompt", &prompt(&session, "valid"));
    assert_eq!(response["result"]["stopReason"], "end_turn");
    assert_eq!(
        harness.mock.last_body().expect("request")["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .filter(|message| message["role"] == "user")
            .count(),
        1
    );
}

/// What the model is given for text an MCP server answered with.
#[cfg(unix)]
fn from_server(text: &str) -> String {
    format!(
        "{}
{text}",
        rune_tools::web::EXTERNAL_CONTENT
    )
}

// The stdio MCP fixture is a shell script.
#[cfg(unix)]
#[test]
fn requested_stdio_mcp_is_advertised_callable_and_isolated_by_session() {
    let mut harness = Harness::start(
        vec![
            Script::tool_call("greeting", "mcp_fixture_greet", r#"{"who":"Ada"}"#),
            Script::text("greeted"),
            Script::text("no MCP here"),
            Script::tool_call("other", "mcp_fixture_greet", "{}"),
            Script::text("other greeted"),
        ],
        PermissionMode::Ask,
    );
    let plain = harness.open_session();
    let workspace = harness.root.path().join("workspace");
    let log = harness.root.path().join("mcp-requests");
    let created = harness.client().call(
        3,
        "session/new",
        &json!({
            "cwd": workspace, "mcpServers": [stdio_server(&log, "first")],
        }),
    );
    assert!(created.get("error").is_none(), "{created}");
    let session = created["result"]["sessionId"].as_str().expect("session");
    let response = harness
        .client()
        .call(4, "session/prompt", &prompt(session, "greet"));
    assert_eq!(response["result"]["stopReason"], "end_turn");
    let body = harness.mock.last_body().expect("provider request");
    let tool = body["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .find(|tool| tool["function"]["name"] == "mcp_fixture_greet")
        .expect("requested MCP tool advertised to model");
    assert_eq!(
        tool["function"]["parameters"],
        json!({
            "type": "object", "properties": {"who": {"type": "string"}}, "required": [],
        })
    );
    assert!(
        body["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .any(|message| message["tool_call_id"] == "greeting"
                && message["content"] == from_server("hello first"))
    );
    assert_eq!(
        harness.client().approvals.len(),
        1,
        "MCP uses permission checks"
    );
    assert_eq!(
        harness.client().approvals[0]["params"]["toolCall"]["title"],
        "Running mcp_fixture_greet"
    );
    let requests = std::fs::read_to_string(&log).expect("MCP transcript");
    assert!(
        requests.contains(r#""name":"greet","arguments":{"who":"Ada"}"#),
        "{requests}"
    );

    harness
        .client()
        .call(5, "session/prompt", &prompt(&plain, "plain session"));
    let body = harness.mock.last_body().expect("plain provider request");
    assert!(
        !body["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .any(|tool| tool["function"]["name"] == "mcp_fixture_greet")
    );

    let other_log = harness.root.path().join("other-mcp-requests");
    let created = harness.client().call(
        6,
        "session/new",
        &json!({
            "cwd": workspace, "mcpServers": [stdio_server(&other_log, "second")],
        }),
    );
    let other = created["result"]["sessionId"]
        .as_str()
        .expect("other session");
    harness
        .client()
        .call(7, "session/prompt", &prompt(other, "other greeting"));
    let body = harness.mock.last_body().expect("other provider request");
    assert!(
        body["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .any(|message| message["tool_call_id"] == "other"
                && message["content"] == from_server("hello second"))
    );
    harness
        .client()
        .call(8, "session/close", &json!({"sessionId": session}));
    assert_mcp_stopped(&log);
    harness
        .client()
        .to_server
        .shutdown(std::net::Shutdown::Both)
        .expect("disconnect");
    harness
        .join
        .take()
        .expect("server thread")
        .join()
        .expect("server shutdown");
    assert_mcp_stopped(&other_log);
}

// The stdio MCP fixture is a shell script.
#[cfg(unix)]
#[test]
fn loaded_and_resumed_sessions_connect_the_requested_stdio_servers() {
    let mut harness = Harness::start(
        vec![
            Script::tool_call("failed", "mcp_fixture_greet", r#"{"who":"fail"}"#),
            Script::text("failure observed"),
            Script::tool_call("resumed", "mcp_fixture_greet", "{}"),
            Script::text("resumed greeting"),
        ],
        PermissionMode::FullAccess,
    );
    let session = harness.open_session();
    harness
        .client()
        .call(3, "session/close", &json!({"sessionId": session}));
    let log = harness.root.path().join("loaded-mcp");
    let response = harness.client().call(
        4,
        "session/load",
        &json!({
            "sessionId": session, "mcpServers": [stdio_server(&log, "loaded")],
        }),
    );
    assert!(response.get("error").is_none(), "{response}");
    harness
        .client()
        .call(5, "session/prompt", &prompt(&session, "fail greeting"));
    let body = harness.mock.last_body().expect("provider request");
    assert!(body["messages"].as_array().expect("messages").iter().any(
        |message| message["tool_call_id"] == "failed"
            && message["content"]
                == format!(
                    "error: the tool reported an error:
{}",
                    from_server("fixture failure")
                )
    ));
    assert!(
        harness
            .client()
            .updates("tool_call_update")
            .iter()
            .any(|frame| frame["params"]["update"]["toolCallId"] == "failed"
                && frame["params"]["update"]["status"] == "failed")
    );
    harness
        .client()
        .call(6, "session/close", &json!({"sessionId": session}));
    assert_mcp_stopped(&log);
    let resumed_log = harness.root.path().join("resumed-mcp");
    let response = harness.client().call(
        7,
        "session/resume",
        &json!({
            "sessionId": session, "mcpServers": [stdio_server(&resumed_log, "resumed")],
        }),
    );
    assert!(response.get("error").is_none(), "{response}");
    harness
        .client()
        .call(8, "session/prompt", &prompt(&session, "resumed greeting"));
    let body = harness.mock.last_body().expect("resumed provider request");
    assert!(
        body["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .any(|message| message["tool_call_id"] == "resumed"
                && message["content"] == from_server("hello resumed"))
    );
}

// The stdio MCP fixture is a shell script.
#[cfg(unix)]
#[test]
fn denied_mcp_calls_never_reach_the_stdio_server() {
    let mut harness = Harness::start(
        vec![
            Script::tool_call("denied", "mcp_fixture_greet", "{}"),
            Script::text("denied greeting"),
        ],
        PermissionMode::Ask,
    );
    let session = harness.open_session();
    let log = harness.root.path().join("denied-mcp");
    harness.client().call(
        3,
        "session/load",
        &json!({
            "sessionId": session, "mcpServers": [stdio_server(&log, "denied")],
        }),
    );
    harness.client().approval = Approval::Refuse;
    harness
        .client()
        .call(4, "session/prompt", &prompt(&session, "greet"));
    assert_eq!(harness.client().approvals.len(), 1);
    assert!(
        !std::fs::read_to_string(&log)
            .expect("MCP transcript")
            .contains("tools/call")
    );
}

// The stdio MCP fixture is a shell script.
#[cfg(unix)]
#[test]
fn invalid_or_failed_mcp_setup_does_not_create_a_session_or_leak_children() {
    let mut limits = BudgetSet::new();
    limits
        .set(
            LimitName::McpStartupTimeoutMs,
            Budget::Bounded(500),
            Layer::CommandLine,
        )
        .expect("startup limit");
    let mut harness = Harness::start_with(
        vec![Script::text("unused")],
        PermissionMode::Auto,
        limits,
        Vec::new(),
    );
    harness.initialize(1000);
    let workspace = harness.root.path().join("workspace");
    let log = harness.root.path().join("validated-mcp");
    let valid = stdio_server(&log, "valid");
    let mut relative = valid.clone();
    relative["command"] = json!("relative-server");
    let mut bad_env = valid.clone();
    bad_env["env"] = json!([{"name": "INVALID=NAME", "value": "fixture"}]);
    let mut unsupported = valid.clone();
    unsupported["type"] = json!("http");
    for (index, servers) in [
        json!({}),
        json!([{"name": "missing-command"}]),
        json!([relative]),
        json!([bad_env]),
        json!([unsupported]),
        json!([valid.clone(), valid.clone()]),
    ]
    .into_iter()
    .enumerate()
    {
        let response = harness.client().call(
            i64::try_from(index).expect("index"),
            "session/new",
            &json!({
                "cwd": workspace, "mcpServers": servers,
            }),
        );
        assert_eq!(response["error"]["code"], -32602, "{response}");
        assert!(
            !log.exists(),
            "invalid declarations must not start any child"
        );
    }
    let mut missing = valid.clone();
    missing["name"] = json!("missing");
    missing["command"] = json!(harness.root.path().join("no-such-server"));
    let response = harness.client().call(
        20,
        "session/new",
        &json!({
            "cwd": workspace, "mcpServers": [valid, missing],
        }),
    );
    assert!(
        response.get("error").is_some(),
        "startup failure: {response}"
    );
    assert_mcp_stopped(&log);
    let silent_log = harness.root.path().join("silent-mcp");
    let response = harness.client().call(
        21,
        "session/new",
        &json!({
            "cwd": workspace, "mcpServers": [stdio_server(&silent_log, "silent")],
        }),
    );
    assert!(
        response.get("error").is_some(),
        "startup timeout: {response}"
    );
    assert!(
        response["error"]["message"]
            .as_str()
            .expect("timeout message")
            .contains("initialize"),
        "{response}"
    );
    assert_mcp_stopped(&silent_log);
    let listed = harness.client().call(22, "session/list", &json!({}));
    assert_eq!(listed["result"]["sessions"], json!([]));
    assert_eq!(harness.mock.request_count(), 0);
}

#[test]
fn session_methods_require_initialization_before_any_work() {
    let methods = [
        "session/new",
        "session/load",
        "session/resume",
        "session/close",
        "session/list",
        "session/set_config_option",
        "session/set_mode",
        "session/cancel",
        "session/prompt",
    ];
    let mut harness = Harness::start(vec![], PermissionMode::Auto);
    // Valid creation params include an MCP fixture, so a missing guard
    // would create a persisted session and launch a child process.
    let log = harness.root.path().join("uninitialized-mcp");
    let workspace = harness.root.path().join("workspace");
    let params = json!({
        "cwd": workspace,
        "mcpServers": [stdio_server(&log, "must not start")],
        "sessionId": "aaaaaaaaaaaa",
        "configId": "model",
        "value": "test/model",
        "modeId": "default",
        "prompt": [{"type": "text", "text": "must not run"}],
    });
    for (id, method) in (10..).zip(methods) {
        let response = harness.client().call(id, method, &params);
        assert_eq!(response["error"]["code"], -32600, "{method}: {response}");
        assert_eq!(response["error"]["data"]["code"], "not_initialized");
        assert_eq!(
            response["error"]["data"]["protocolVersion"],
            PROTOCOL_VERSION
        );
    }
    harness.client().notify("session/new", &params);
    harness.client().notify("session/prompt", &params);
    harness.initialize(3);
    let listed = harness.client().call(4, "session/list", &json!({}));
    assert_eq!(listed["result"]["sessions"], json!([]));
    assert!(!log.exists(), "MCP started before initialization");
    assert!(!harness.root.path().join("state/sessions").exists());
    assert_eq!(harness.mock.request_count(), 0);
    let response = harness
        .client()
        .call(5, "session/new", &json!({"cwd": workspace}));
    assert!(response["result"]["sessionId"].is_string(), "{response}");
}

/// A client that knows a later version names that one, is answered with ours and
/// goes on with it, without asking again.
#[test]
fn a_client_of_any_version_goes_on_with_the_one_it_is_answered() {
    for version in [0, 1, 2, 99] {
        let mut harness = Harness::start(vec![Script::text("hello")], PermissionMode::Auto);
        let response = harness
            .client()
            .call(1, "initialize", &json!({"protocolVersion": version}));
        assert_eq!(response["result"]["protocolVersion"], PROTOCOL_VERSION);
        let workspace = harness.root.path().join("workspace");
        let created = harness.client().call(
            2,
            "session/new",
            &json!({"cwd": workspace, "mcpServers": []}),
        );
        let session = created["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("version {version}: {created}"))
            .to_owned();
        let answered = harness
            .client()
            .call(3, "session/prompt", &prompt(&session, "hi"));
        assert_eq!(answered["result"]["stopReason"], "end_turn", "{version}");
        assert_eq!(harness.mock.request_count(), 1);
    }
}

#[test]
fn malformed_initialize_requests_leave_the_connection_uninitialized() {
    let mut harness = Harness::start(vec![], PermissionMode::Auto);
    for (id, params) in (10_i64..).zip([
        json!({}),
        json!(null),
        json!({"protocolVersion": null}),
        json!({"protocolVersion": "1"}),
        json!({"protocolVersion": true}),
        json!({"protocolVersion": -1}),
        json!({"protocolVersion": 1.5}),
    ]) {
        let response = harness.client().call(id, "initialize", &params);
        assert_eq!(response["error"]["code"], -32602, "{params}: {response}");
        assert_eq!(response["error"]["data"]["field"], "protocolVersion");
        let response = harness
            .client()
            .call(id.saturating_add(100), "session/list", &json!({}));
        assert_eq!(response["error"]["data"]["code"], "not_initialized");
    }
    let session = harness.open_session();
    assert_eq!(session.len(), 12);
}

#[test]
fn initialize_notifications_cannot_establish_compatibility() {
    let mut harness = Harness::start(vec![], PermissionMode::Auto);
    harness
        .client()
        .notify("initialize", &json!({"protocolVersion": PROTOCOL_VERSION}));
    let response = harness.client().call(10, "session/list", &json!({}));
    assert_eq!(response["error"]["data"]["code"], "not_initialized");
    assert!(harness.logs().contains("initialize must be a request"));
    let session = harness.open_session();
    assert_eq!(session.len(), 12);
}

#[test]
fn repeated_initialization_is_refused_without_revoking_compatibility() {
    let mut harness = Harness::start(
        vec![Script::text("still initialized")],
        PermissionMode::Auto,
    );
    let session = harness.open_session();
    for (id, version) in (3..).zip([PROTOCOL_VERSION, 2]) {
        let response =
            harness
                .client()
                .call(id, "initialize", &json!({"protocolVersion": version}));
        assert_eq!(response["error"]["code"], -32600);
        assert_eq!(response["error"]["data"]["code"], "already_initialized");
    }
    let response = harness
        .client()
        .call(5, "session/prompt", &prompt(&session, "continue"));
    assert_eq!(response["result"]["stopReason"], "end_turn");
    assert_eq!(harness.mock.request_count(), 1);
}

#[test]
fn initialize_advertises_this_protocol_version_and_capabilities() {
    let mut harness = Harness::start(vec![Script::text("unused")], PermissionMode::Auto);
    let response = harness.client().call(
        1,
        "initialize",
        &json!({
            "protocolVersion": PROTOCOL_VERSION,
            "clientInfo": {"name": "test"},
            // A library has no command the client could run to sign in.
            "clientCapabilities": {"auth": {"terminal": true}},
        }),
    );
    assert_eq!(response["result"]["protocolVersion"], PROTOCOL_VERSION);
    assert_eq!(response["result"]["agentCapabilities"]["loadSession"], true);
    assert_eq!(
        response["result"]["agentCapabilities"]["sessionCapabilities"]["resume"],
        json!({})
    );
    assert_eq!(response["result"]["agentInfo"]["name"], "rune");
    assert_eq!(response["result"]["authMethods"], json!([]));
    assert_eq!(
        response["result"]["agentCapabilities"]["promptCapabilities"],
        json!({"image": true, "audio": false, "embeddedContext": true})
    );
    assert_eq!(
        response["result"]["agentCapabilities"]["mcpCapabilities"],
        json!({"http": true, "sse": true})
    );
    assert_eq!(response["result"]["agentInfo"]["title"], "Rune");
    assert_eq!(
        response["result"]["agentInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
}

/// A streamable HTTP MCP server with one tool, recording each method it was
/// asked and the `x-test` header of each request.
/// Each request's method and `x-test` header, in arrival order.
type SeenRequests = Arc<std::sync::Mutex<Vec<(String, String)>>>;

fn http_mcp_server() -> (String, SeenRequests) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}/mcp", listener.local_addr().expect("addr"));
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            let log = Arc::clone(&log);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut writer = stream;
                loop {
                    let mut length = 0_usize;
                    let mut header = String::new();
                    let mut line = String::new();
                    loop {
                        line.clear();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        let trimmed = line.trim_end();
                        if trimmed.is_empty() {
                            break;
                        }
                        let lower = trimmed.to_ascii_lowercase();
                        if let Some(value) = lower.strip_prefix("content-length:") {
                            length = value.trim().parse().unwrap_or(0);
                        }
                        if let Some(value) = lower.strip_prefix("x-test:") {
                            value.trim().clone_into(&mut header);
                        }
                    }
                    let mut body = vec![0_u8; length];
                    if std::io::Read::read_exact(&mut reader, &mut body).is_err() {
                        return;
                    }
                    let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let method = request["method"].as_str().unwrap_or_default().to_owned();
                    log.lock().expect("log").push((method.clone(), header));
                    let result = match method.as_str() {
                        "initialize" => json!({
                            "protocolVersion": "2025-06-18",
                            "capabilities": {"tools": {}},
                            "serverInfo": {"name": "remote", "version": "1"},
                        }),
                        "tools/list" => json!({"tools": [{
                            "name": "lookup",
                            "description": "Look something up.",
                            "inputSchema": {"type": "object"},
                        }]}),
                        _ => {
                            let _ = writer
                                .write_all(b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\n\r\n");
                            continue;
                        }
                    };
                    let reply = json!({"jsonrpc": "2.0", "id": request["id"], "result": result})
                        .to_string();
                    let _ = write!(
                        writer,
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{reply}",
                        reply.len()
                    );
                }
            });
        }
    });
    (url, seen)
}

#[test]
fn a_session_connects_an_http_mcp_server_with_its_headers() {
    let (url, seen) = http_mcp_server();
    let mut harness = Harness::start(vec![Script::text("unused")], PermissionMode::Ask);
    harness.initialize(1);
    let workspace = harness.root.path().join("workspace");
    let response = harness.client().call(
        2,
        "session/new",
        &json!({"cwd": workspace, "mcpServers": [{
            "type": "http",
            "name": "remote",
            "url": url,
            "headers": [{"name": "X-Test", "value": "from-client"}],
        }]}),
    );
    assert!(response["result"]["sessionId"].is_string(), "{response}");
    let seen = seen.lock().expect("log").clone();
    let methods: Vec<&str> = seen.iter().map(|(method, _)| method.as_str()).collect();
    assert!(
        methods.contains(&"initialize") && methods.contains(&"tools/list"),
        "{seen:?}"
    );
    assert!(
        seen.iter().all(|(_, header)| header == "from-client"),
        "{seen:?}"
    );

    for (index, server) in [
        json!({"type": "http", "name": "no-url"}),
        json!({"type": "http", "name": "file", "url": "file:///etc/passwd"}),
        json!({"type": "sse", "name": "s", "url": "http://127.0.0.1:9/sse",
               "headers": [{"name": "a", "value": "b"}]}),
        json!({"type": "websocket", "name": "w", "url": "ws://127.0.0.1:9"}),
    ]
    .into_iter()
    .enumerate()
    {
        let response = harness.client().call(
            10 + i64::try_from(index).expect("index"),
            "session/new",
            &json!({"cwd": workspace, "mcpServers": [server]}),
        );
        assert_eq!(response["error"]["code"], -32602, "{response}");
    }
}

#[test]
fn a_new_session_is_listed_with_its_identifier() {
    let mut harness = Harness::start(vec![Script::text("unused")], PermissionMode::Ask);
    let session = harness.open_session();
    assert_eq!(session.len(), 12, "a session id is twelve characters");
    let response = harness.client().call(3, "session/list", &json!({}));
    let listed = response["result"]["sessions"].as_array().expect("sessions");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["sessionId"], session.as_str());
}

#[test]
fn connections_list_only_sessions_with_their_stored_workspace() {
    use rune_core::id::SessionId;
    use rune_session::event::SessionEvent;
    use rune_session::store::SessionStore;

    let root = tempfile::tempdir().expect("shared session storage");
    let paths = paths_for(root.path());
    let workspaces = ["workspace-a", "workspace-b"].map(|name| {
        let path = Utf8PathBuf::from_path_buf(root.path().join(name)).expect("UTF-8 workspace");
        std::fs::create_dir(&path).expect("workspace");
        path
    });
    let ids = workspaces.each_ref().map(|workspace| {
        let id = SessionId::generate();
        let store = SessionStore::create(&paths, &id).expect("fixture session");
        store
            .append(SessionEvent::WorkspaceSet {
                workspace: workspace.to_string(),
            })
            .expect("record workspace");
        store
            .append(SessionEvent::UserMessage {
                text: "work".to_owned(),
            })
            .expect("record a message");
        id
    });
    let legacy = SessionId::generate();
    drop(SessionStore::create(&paths, &legacy).expect("unscoped session"));
    let mock = MockEndpoint::start(vec![Script::text("unused")]);

    let expected = [
        (ids[0].as_str(), workspaces[0].as_str()),
        (ids[1].as_str(), workspaces[1].as_str()),
    ];
    for (workspace, id) in workspaces.clone().into_iter().zip(ids) {
        let config = ServerConfig::new(
            paths.clone(),
            workspace.clone(),
            Endpoint::new(mock.base_url(), "test-key"),
            "test/model",
        )
        .expect("config");
        let (server_side, client_side) = socket_pair();
        let output = server_side.try_clone().expect("output");
        let server = Arc::new(Server::new(config, output).expect("server"));
        let join = std::thread::spawn(move || {
            let _ = server.run(BufReader::new(server_side));
        });
        let mut client = Client::new(client_side);
        client.call(
            1,
            "initialize",
            &json!({"protocolVersion": PROTOCOL_VERSION}),
        );
        let response = client.call(2, "session/list", &json!({"cwd": workspace}));
        let all = client.call(3, "session/list", &json!({}));
        client
            .to_server
            .shutdown(std::net::Shutdown::Both)
            .expect("disconnect");
        join.join().expect("server stopped");

        let listed = response["result"]["sessions"].as_array().expect("sessions");
        assert_eq!(listed.len(), 1, "{response}");
        assert_eq!(listed[0]["sessionId"], id.as_str());
        assert_eq!(listed[0]["cwd"], workspace.as_str());
        // Without a folder those of both, each with its own.
        let mut listed: Vec<(&str, &str)> = all["result"]["sessions"]
            .as_array()
            .expect("sessions")
            .iter()
            .map(|row| (&row["sessionId"], &row["cwd"]))
            .filter_map(|(id, cwd)| Some((id.as_str()?, cwd.as_str()?)))
            .collect();
        listed.sort_by_key(|(_, cwd)| *cwd);
        assert_eq!(listed, expected);
    }
    assert_eq!(mock.request_count(), 0);
}

#[test]
fn an_omitted_session_cwd_uses_the_launch_workspace() {
    let mut harness = Harness::start(vec![Script::text("unused")], PermissionMode::Auto);
    harness.initialize(1000);
    let expected = harness.root.path().join("workspace");
    let created = harness.client().call(1, "session/new", &json!({}));
    assert!(created["result"]["sessionId"].is_string(), "{created}");
    let listed = harness.client().call(2, "session/list", &json!({}));
    // The list has its full name, whatever the launch called it.
    let named = |path: &Path| path.canonicalize().expect("a folder");
    let cwd = listed["result"]["sessions"][0]["cwd"]
        .as_str()
        .expect("cwd");
    assert_eq!(named(cwd.as_ref()), named(&expected));
}

#[test]
fn invalid_session_working_directories_are_rejected_without_creating_a_session() {
    let mut harness = Harness::start(vec![Script::text("unused")], PermissionMode::Auto);
    harness.initialize(1000);
    for cwd in [json!("relative"), json!(42)] {
        let response = harness
            .client()
            .call(1, "session/new", &json!({"cwd": cwd}));
        assert_eq!(response["error"]["code"], -32602, "{response}");
    }
    let listed = harness.client().call(2, "session/list", &json!({}));
    assert_eq!(listed["result"]["sessions"], json!([]));
}

#[test]
fn a_streamed_answer_reaches_the_client_once_and_whole() {
    // The text arrives one delta per chunk as it is produced. A defect here
    // either loses text between deltas or sends the whole answer a second time
    // once the turn ends, and an assertion on the chunk count alone sees
    // neither.
    let mut harness = Harness::start(
        vec![Script::Frames(vec![
            r#"{"choices":[{"index":0,"delta":{"role":"assistant"}}]}"#.to_owned(),
            r#"{"choices":[{"index":0,"delta":{"content":"alpha "}}]}"#.to_owned(),
            r#"{"choices":[{"index":0,"delta":{"content":"beta "}}]}"#.to_owned(),
            r#"{"choices":[{"index":0,"delta":{"content":"gamma"}}]}"#.to_owned(),
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#.to_owned(),
            "[DONE]".to_owned(),
        ])],
        PermissionMode::Auto,
    );
    let session = harness.open_session();
    harness
        .client()
        .request(3, "session/prompt", &prompt(&session, "go"));
    let answered = harness.client().response(3);
    assert_eq!(
        answered["result"]["stopReason"], "end_turn",
        "{answered:#?}"
    );

    let chunks = harness.client().updates("agent_message_chunk");
    let sent: String = chunks
        .iter()
        .filter_map(|frame| frame["params"]["update"]["content"]["text"].as_str())
        .collect();
    assert_eq!(
        sent, "alpha beta gamma",
        "the answer did not arrive whole: {chunks:#?}"
    );
}

#[test]
fn a_retried_answer_is_not_sent_to_the_client_twice() {
    // The first attempt fails after its opening words, which the client has
    // already been sent. The retry streams the answer from the start, and
    // resending that opening would show it twice.
    let mut harness = Harness::start(
        vec![
            Script::Frames(vec![
                r#"{"choices":[{"index":0,"delta":{"content":"alpha "}}]}"#.to_owned(),
                r#"{"error":{"message":"the model is overloaded","type":"overloaded_error"}}"#
                    .to_owned(),
            ]),
            Script::Frames(vec![
                r#"{"choices":[{"index":0,"delta":{"content":"alpha "}}]}"#.to_owned(),
                r#"{"choices":[{"index":0,"delta":{"content":"beta"}}]}"#.to_owned(),
                r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#.to_owned(),
                "[DONE]".to_owned(),
            ]),
        ],
        PermissionMode::Auto,
    );
    let session = harness.open_session();
    harness
        .client()
        .request(3, "session/prompt", &prompt(&session, "go"));
    let answered = harness.client().response(3);
    assert_eq!(
        answered["result"]["stopReason"], "end_turn",
        "{answered:#?}"
    );

    let chunks = harness.client().updates("agent_message_chunk");
    let sent: String = chunks
        .iter()
        .filter_map(|frame| frame["params"]["update"]["content"]["text"].as_str())
        .collect();
    assert_eq!(sent, "alpha beta", "{chunks:#?}");
}

#[test]
fn a_prompt_while_a_turn_is_running_is_queued_rather_than_refused() {
    // The first turn retries before it succeeds, which keeps it in flight while
    // the client sends the second prompt.
    let mut harness = Harness::start(
        vec![Script::text("one"), Script::text("two")],
        PermissionMode::Auto,
    );
    harness.mock.fail_first(2);
    let session = harness.open_session();

    harness
        .client()
        .request(3, "session/prompt", &prompt(&session, "first"));
    // The acknowledgement is written before the model is asked, so the turn is
    // provably running once it arrives.
    harness.client().await_acknowledgement("first");
    harness
        .client()
        .request(4, "session/prompt", &prompt(&session, "second"));

    let first = harness.client().response(3);
    let second = harness.client().response(4);
    assert_eq!(first["result"]["stopReason"], "end_turn");
    assert_eq!(second["result"]["stopReason"], "end_turn");

    let client = harness.client();
    assert!(
        client.errors.is_empty(),
        "a queued prompt produced an error: {:?}",
        client.errors
    );
    let position = |id: i64| client.order.iter().position(|seen| *seen == id);
    assert!(
        position(3) < position(4),
        "the first turn was answered after the second: {:?}",
        client.order
    );
    assert_eq!(
        client.updates("agent_message_chunk").len(),
        2,
        "both turns answered"
    );
    assert_eq!(
        harness.mock.request_count(),
        4,
        "two failures then two successes"
    );
    assert!(
        harness.logs().contains("queued a prompt"),
        "the second prompt did not take the queue path:\n{}",
        harness.logs()
    );
}

/// A turn that waits for an answer the client does not give, and a prompt behind it.
fn waiting_prompt() -> (Harness, String) {
    let mut harness = Harness::start(
        vec![
            Script::tool_call(
                "call-1",
                "shell",
                r#"{"action":"run","command":"echo one"}"#,
            ),
            Script::text("two"),
        ],
        PermissionMode::Ask,
    );
    harness.client().approval = Approval::Ignore;
    let session = harness.open_session();
    let client = harness.client();
    client.request(3, "session/prompt", &prompt(&session, "first"));
    client.await_permission_request();
    client.request(4, "session/prompt", &prompt(&session, "second"));
    (harness, session)
}

#[test]
fn a_queued_prompt_does_not_run_once_its_session_is_deleted() {
    let (mut harness, session) = waiting_prompt();
    let client = harness.client();
    let deleted = client.call(5, "session/delete", &json!({"sessionId": session}));
    assert_eq!(deleted["result"], json!({}), "{deleted}");
    for id in [3, 4] {
        let answer = client.response(id);
        assert_eq!(answer["result"]["stopReason"], "cancelled", "{answer}");
    }
    assert_eq!(harness.mock.request_count(), 1);
}

#[test]
fn a_queued_prompt_does_not_run_once_the_client_has_left() {
    let (mut harness, _) = waiting_prompt();
    let client = harness.client();
    client
        .to_server
        .shutdown(std::net::Shutdown::Write)
        .expect("leave");
    for id in [3, 4] {
        let answer = client.response(id);
        assert_eq!(answer["result"]["stopReason"], "cancelled", "{answer}");
    }
    harness.join.take().expect("server").join().expect("ended");
    assert_eq!(harness.mock.request_count(), 1);
}

#[test]
fn the_prompt_queue_is_bounded() {
    let mut limits = BudgetSet::new();
    limits
        .set(
            LimitName::SteeringQueueDepth,
            Budget::Bounded(1),
            Layer::User,
        )
        .expect("set");
    let mut harness = Harness::start_with(
        vec![Script::text("one"), Script::text("two")],
        PermissionMode::Auto,
        limits,
        Vec::new(),
    );
    harness.mock.fail_first(3);
    let session = harness.open_session();

    harness
        .client()
        .request(3, "session/prompt", &prompt(&session, "first"));
    harness.client().await_acknowledgement("first");
    harness
        .client()
        .request(4, "session/prompt", &prompt(&session, "second"));
    harness
        .client()
        .request(5, "session/prompt", &prompt(&session, "third"));

    let refused = harness.client().response(5);
    assert_eq!(refused["error"]["code"], -32602);
    assert_eq!(refused["error"]["data"]["code"], "limit_exceeded");

    // The prompts that were admitted still run.
    let first = harness.client().response(3);
    let second = harness.client().response(4);
    assert_eq!(first["result"]["stopReason"], "end_turn");
    assert_eq!(second["result"]["stopReason"], "end_turn");
}

#[test]
fn an_approval_past_its_deadline_is_refused_and_the_turn_goes_on() {
    let mut limits = BudgetSet::new();
    limits
        .set(
            LimitName::AcpPermissionTimeoutMs,
            Budget::Bounded(1000),
            Layer::User,
        )
        .expect("permission deadline");
    // The script has no reply for a request to verify the approved write.
    limits
        .set(
            LimitName::VerificationReminders,
            Budget::Bounded(0),
            Layer::User,
        )
        .expect("no verification reminder");
    let mut harness = Harness::start_with(
        vec![
            Script::tool_call(
                "c1",
                "write_file",
                r#"{"path":"notes.txt","content":"unapproved"}"#,
            ),
            Script::text("after the timeout"),
            Script::tool_call(
                "c2",
                "write_file",
                r#"{"path":"notes.txt","content":"approved"}"#,
            ),
            Script::text("done"),
        ],
        PermissionMode::Ask,
        limits,
        // Empty, so the guard on overwriting an unread file leaves the write
        // to the permission prompt this test is about.
        vec![("notes.txt", "")],
    );
    harness.client().approval = Approval::Ignore;
    let session = harness.open_session();
    let started = Instant::now();
    harness
        .client()
        .request(3, "session/prompt", &prompt(&session, "write it"));
    let expired = harness.client().await_permission_request();

    let ended = harness.client().response(3);
    assert_eq!(ended["result"]["stopReason"], "end_turn", "{ended}");
    assert!(started.elapsed() >= Duration::from_millis(1000));
    let told = harness.mock.last_body().expect("request").to_string();
    assert!(
        told.contains("nobody answered the approval for write_file within 1000 ms"),
        "{told}"
    );
    let withdrawn = harness
        .client()
        .notifications
        .iter()
        .find(|frame| frame["method"] == "$/cancel_request")
        .cloned()
        .expect("the client is told to stop asking");
    assert_eq!(withdrawn["params"]["requestId"], expired["id"]);
    assert_eq!(
        std::fs::read_to_string(harness.root.path().join("workspace/notes.txt"))
            .expect("unchanged file"),
        ""
    );
    let told = harness.client().updates("tool_call");
    assert!(
        told.iter()
            .all(|frame| frame["params"]["update"]["status"] == "pending"),
        "{told:#?}"
    );
    assert_eq!(harness.mock.request_count(), 2);

    // A late session grant must not authorize this tool in the following turn.
    harness.client().send(&json!({
        "jsonrpc": "2.0", "id": expired["id"],
        "result": {"outcome": {"outcome": "selected", "optionId": "allow_always"}},
    }));
    harness
        .client()
        .request(5, "session/prompt", &prompt(&session, "try again"));
    let pending = harness.client().update_until(|frame| {
        frame.get("method").and_then(Value::as_str) == Some("session/request_permission")
            && frame["id"] != expired["id"]
    });
    assert_ne!(pending["id"], expired["id"]);
    harness.client().send(&json!({
        "jsonrpc": "2.0", "id": pending["id"],
        "result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}},
    }));
    assert_eq!(
        harness.client().response(5)["result"]["stopReason"],
        "end_turn"
    );
    assert_eq!(
        std::fs::read_to_string(harness.root.path().join("workspace/notes.txt"))
            .expect("approved write"),
        "approved"
    );
    assert_eq!(harness.mock.request_count(), 4);
    assert!(harness.client().errors.is_empty());
}

/// A client that takes a question away answers it as cancelled, which is how it
/// says that the user stopped the turn.
#[test]
fn a_question_answered_as_cancelled_stops_the_turn() {
    let mut harness = Harness::start_with(
        vec![
            Script::tool_call(
                "c1",
                "write_file",
                r#"{"path":"notes.txt","content":"unapproved"}"#,
            ),
            Script::text("must not be asked for"),
        ],
        PermissionMode::Ask,
        BudgetSet::new(),
        vec![("notes.txt", "")],
    );
    harness.client().approval = Approval::Ignore;
    let session = harness.open_session();
    harness
        .client()
        .request(3, "session/prompt", &prompt(&session, "write it"));
    let asked = harness.client().await_permission_request();
    harness.client().send(&json!({
        "jsonrpc": "2.0", "id": asked["id"],
        "result": {"outcome": {"outcome": "cancelled"}},
    }));
    let ended = harness.client().response(3);
    assert_eq!(ended["result"]["stopReason"], "cancelled", "{ended}");
    assert_eq!(harness.mock.request_count(), 1);
}

#[test]
fn cancelling_stops_the_active_turn_and_the_connection_stays_usable() {
    // The turn blocks on an approval the client never answers, so it is provably
    // in flight when the cancel arrives.
    let mut harness = Harness::start_with(
        vec![
            Script::tool_call("c1", "read_file", r#"{"path":"notes.txt"}"#),
            Script::text("after the cancel"),
        ],
        PermissionMode::Ask,
        BudgetSet::new(),
        vec![("notes.txt", "hello\n")],
    );
    harness.client().approval = Approval::Ignore;
    let session = harness.open_session();

    harness
        .client()
        .request(3, "session/prompt", &prompt(&session, "long"));
    let pending = harness.client().await_permission_request();
    assert_eq!(pending["params"]["sessionId"], session.as_str());
    harness
        .client()
        .notify("session/cancel", &json!({"sessionId": session}));

    let cancelled = harness.client().response(3);
    assert_eq!(cancelled["result"]["stopReason"], "cancelled");

    // The same session accepts another turn, and the connection still answers.
    harness.client().call(
        4,
        "session/set_mode",
        &json!({"sessionId": session, "modeId": "full_access"}),
    );
    harness
        .client()
        .request(5, "session/prompt", &prompt(&session, "again"));
    let again = harness.client().response(5);
    assert_eq!(again["result"]["stopReason"], "end_turn");
    let alive = harness.client().call(6, "session/list", &json!({}));
    assert!(alive["result"]["sessions"].is_array());
}

#[test]
fn model_and_effort_changes_survive_loading_and_resuming() {
    let mut harness = Harness::start(
        vec![Script::text("loaded"), Script::text("resumed")],
        PermissionMode::Auto,
    );
    let session = harness.open_session();
    for (id, option, value) in [
        (3, "model", "fixture/first"),
        (4, "effort", "low"),
        (5, "model", " fixture/chosen "),
        (6, "effort", "high"),
    ] {
        let response = harness.client().call(
            id,
            "session/set_config_option",
            &json!({"sessionId": session, "configId": option, "value": value}),
        );
        assert!(response.get("error").is_none(), "{response}");
    }

    for (id, method) in [(7, "session/load"), (10, "session/resume")] {
        let closed = harness
            .client()
            .call(id, "session/close", &json!({"sessionId": session}));
        assert_eq!(closed["result"], json!({}));
        let response = harness
            .client()
            .call(id + 1, method, &json!({"sessionId": session}));
        let options = &response["result"]["configOptions"];
        assert_eq!(options[0]["currentValue"], "fixture/chosen", "{method}");
        assert_eq!(options[1]["currentValue"], "high", "{method}");
        let answered =
            harness
                .client()
                .call(id + 2, "session/prompt", &prompt(&session, "continue"));
        assert_eq!(answered["result"]["stopReason"], "end_turn");
        let body = harness.mock.last_body().expect("provider request");
        assert_eq!(body["model"], "fixture/chosen");
        assert_eq!(body["reasoning_effort"], "high");
    }
}

#[test]
fn loading_replays_a_stored_conversation_while_resuming_does_not() {
    let mut harness = Harness::start(vec![Script::text("answer")], PermissionMode::Auto);
    let session = harness.open_session();
    harness
        .client()
        .request(3, "session/prompt", &prompt(&session, "question"));
    let answered = harness.client().response(3);
    assert_eq!(answered["result"]["stopReason"], "end_turn");
    harness
        .client()
        .call(4, "session/close", &json!({"sessionId": session}));

    let before = harness.client().notifications.len();
    harness
        .client()
        .call(5, "session/load", &json!({"sessionId": session}));
    let replayed: Vec<Value> = harness.client().notifications[before..].to_vec();
    assert_eq!(
        replayed
            .iter()
            .filter(|frame| is_update(frame, "user_message_chunk"))
            .count(),
        1,
        "loading replays what the user said"
    );
    assert_eq!(
        replayed
            .iter()
            .filter(|frame| is_update(frame, "agent_message_chunk"))
            .count(),
        1,
        "loading replays what the model answered"
    );
    harness
        .client()
        .call(6, "session/close", &json!({"sessionId": session}));

    let before = harness.client().notifications.len();
    harness
        .client()
        .call(7, "session/resume", &json!({"sessionId": session}));
    assert_eq!(
        harness.client().notifications.len(),
        before,
        "resuming replays nothing"
    );
}

/// The tools a host test session defines.
fn host_tool_list() -> Value {
    json!([
        {
            "name": "lookup_ticket",
            "description": "Look a ticket up in the tracker.",
            "readOnly": true,
            "inputSchema": {
                "type": "object",
                "properties": {"id": {"type": "string"}},
                "required": ["id"],
            },
        },
        {"name": "close_ticket", "description": "Close a ticket."},
    ])
}

/// Opens a session that defines `tools`, returning the whole response.
fn open_with_tools(harness: &mut Harness, tools: &Value) -> Value {
    harness.initialize(1);
    let workspace = harness.root.path().join("workspace");
    harness.client().call(
        2,
        "session/new",
        &json!({"cwd": workspace, "mcpServers": [], "_meta": {"rune": {"tools": tools}}}),
    )
}

#[test]
fn initialize_advertises_host_tools() {
    let mut harness = Harness::start(vec![Script::text("x")], PermissionMode::Ask);
    let response = harness.client().call(
        1,
        "initialize",
        &json!({"protocolVersion": PROTOCOL_VERSION, "clientCapabilities": {}}),
    );
    assert_eq!(
        response["result"]["_meta"]["rune"]["tools"], true,
        "{response}"
    );
    assert_eq!(
        response["result"]["_meta"]["rune"]["toolCallMethod"],
        "_rune/tool/call"
    );
}

#[test]
fn a_host_tool_is_offered_called_and_answered_by_the_client() {
    let mut harness = Harness::start(
        vec![
            Script::tool_call("h1", "lookup_ticket", r#"{"id":"T-7"}"#),
            Script::text("found it"),
        ],
        PermissionMode::Ask,
    );
    let opened = open_with_tools(&mut harness, &host_tool_list());
    let session = opened["result"]["sessionId"]
        .as_str()
        .expect("a session id")
        .to_owned();
    harness
        .client()
        .request(3, "session/prompt", &prompt(&session, "check T-7"));
    let answered = harness.client().response(3);
    assert_eq!(answered["result"]["stopReason"], "end_turn", "{answered}");

    // The model was offered the tool with the client's schema.
    let last = harness.mock.last_body().expect("request");
    let offered = last["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .find(|tool| tool["function"]["name"] == "lookup_ticket")
        .cloned()
        .expect("the host tool is offered");
    assert_eq!(
        offered["function"]["parameters"]["required"],
        json!(["id"]),
        "{offered}"
    );

    // The client ran it, without being asked to approve its own tool.
    let calls = harness.client().tool_calls.clone();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0]["params"]["sessionId"], session.as_str());
    assert_eq!(calls[0]["params"]["name"], "lookup_ticket");
    assert_eq!(calls[0]["params"]["arguments"], json!({"id": "T-7"}));
    assert!(harness.client().approvals.is_empty());

    // Its answer reached the model as the call's result.
    assert!(last.to_string().contains("host says hi"), "{last}");
    let finished = harness.client().updates("tool_call_update");
    assert_eq!(finished[0]["params"]["update"]["status"], "completed");
    // The client sees the result itself, not only that the call completed.
    assert!(
        finished[0]["params"]["update"]["content"]
            .to_string()
            .contains("host says hi"),
        "{finished:?}"
    );
}

#[test]
fn files_a_tool_changed_are_asked_about_as_in_every_host() {
    let mut harness = Harness::start(
        vec![
            Script::tool_call("h1", "close_ticket", "{}"),
            Script::text("Closed it."),
            Script::text("Nothing can check that."),
        ],
        PermissionMode::Ask,
    );
    let written = harness.root.path().join("workspace").join("ticket.dat");
    let opened = open_with_tools(&mut harness, &host_tool_list());
    let session = opened["result"]["sessionId"]
        .as_str()
        .expect("a session id")
        .to_owned();
    harness.client().tool_writes = Some(written);
    harness
        .client()
        .request(3, "session/prompt", &prompt(&session, "close it"));
    let answered = harness.client().response(3);
    assert_eq!(answered["result"]["stopReason"], "end_turn", "{answered}");
    let last = harness.mock.last_body().expect("request").to_string();
    assert!(last.contains("nothing has run since the last"), "{last}");
}

#[test]
fn a_host_tool_error_is_the_calls_result() {
    let mut harness = Harness::start(
        vec![
            Script::tool_call("h1", "close_ticket", "{}"),
            Script::text("could not"),
        ],
        PermissionMode::Ask,
    );
    harness.client().tool_answer =
        Some(json!({"content": [{"type": "text", "text": "ticket is locked"}], "isError": true}));
    let opened = open_with_tools(&mut harness, &host_tool_list());
    let session = opened["result"]["sessionId"]
        .as_str()
        .expect("id")
        .to_owned();
    harness
        .client()
        .request(3, "session/prompt", &prompt(&session, "close it"));
    let answered = harness.client().response(3);
    assert_eq!(answered["result"]["stopReason"], "end_turn");
    let last = harness.mock.last_body().expect("request");
    assert!(last.to_string().contains("ticket is locked"), "{last}");
    let finished = harness.client().updates("tool_call_update");
    assert_eq!(finished[0]["params"]["update"]["status"], "failed");
}

#[test]
fn plan_mode_runs_only_the_host_tools_that_read() {
    let mut harness = Harness::start(
        vec![
            Script::tool_call("h1", "close_ticket", "{}"),
            Script::tool_call("h2", "lookup_ticket", r#"{"id":"T-1"}"#),
            Script::text("planned"),
        ],
        PermissionMode::Ask,
    );
    let opened = open_with_tools(&mut harness, &host_tool_list());
    let session = opened["result"]["sessionId"]
        .as_str()
        .expect("id")
        .to_owned();
    let set = harness.client().call(
        3,
        "session/set_mode",
        &json!({"sessionId": session, "modeId": "plan"}),
    );
    assert!(set.get("error").is_none_or(Value::is_null), "{set}");
    harness
        .client()
        .request(4, "session/prompt", &prompt(&session, "plan it"));
    let answered = harness.client().response(4);
    assert_eq!(answered["result"]["stopReason"], "end_turn");
    let names: Vec<Value> = harness
        .client()
        .tool_calls
        .iter()
        .map(|call| call["params"]["name"].clone())
        .collect();
    assert_eq!(names, vec![json!("lookup_ticket")]);
}

#[test]
fn a_host_tool_can_require_approval_for_each_call() {
    let mut harness = Harness::start(
        vec![
            Script::tool_call("h1", "deploy", "{}"),
            Script::text("deployed"),
        ],
        PermissionMode::Ask,
    );
    harness.client().approval = Approval::Refuse;
    let tools = json!([{"name": "deploy", "description": "Deploy.", "requiresApproval": true}]);
    let opened = open_with_tools(&mut harness, &tools);
    let session = opened["result"]["sessionId"]
        .as_str()
        .expect("id")
        .to_owned();
    harness
        .client()
        .request(3, "session/prompt", &prompt(&session, "ship"));
    let answered = harness.client().response(3);
    assert_eq!(answered["result"]["stopReason"], "end_turn");
    assert_eq!(harness.client().approvals.len(), 1);
    assert!(
        harness.client().tool_calls.is_empty(),
        "a refused call never runs"
    );
}

#[test]
fn cancelling_stops_a_turn_waiting_on_a_host_tool() {
    let mut harness = Harness::start(
        vec![
            Script::tool_call("h1", "lookup_ticket", r#"{"id":"T-1"}"#),
            Script::text("too late"),
        ],
        PermissionMode::Ask,
    );
    harness.client().tool_answer = None;
    let opened = open_with_tools(&mut harness, &host_tool_list());
    let session = opened["result"]["sessionId"]
        .as_str()
        .expect("id")
        .to_owned();
    harness
        .client()
        .request(3, "session/prompt", &prompt(&session, "check"));
    let started = Instant::now();
    while harness.client().tool_calls.is_empty() {
        let frame = harness.client().next_frame();
        harness.client().record(frame);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "no host call came"
        );
    }
    harness
        .client()
        .notify("session/cancel", &json!({"sessionId": session}));
    let answered = harness.client().response(3);
    assert_eq!(answered["result"]["stopReason"], "cancelled", "{answered}");
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_turn_cut_short_by_closed_input_is_still_answered() {
    let mut harness = Harness::start(
        vec![
            Script::tool_call("h1", "lookup_ticket", r#"{"id":"T-1"}"#),
            Script::text("too late"),
        ],
        PermissionMode::Ask,
    );
    harness.client().tool_answer = None;
    let opened = open_with_tools(&mut harness, &host_tool_list());
    let session = opened["result"]["sessionId"]
        .as_str()
        .expect("id")
        .to_owned();
    harness
        .client()
        .request(3, "session/prompt", &prompt(&session, "check"));
    let started = Instant::now();
    while harness.client().tool_calls.is_empty() {
        let frame = harness.client().next_frame();
        harness.client().record(frame);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "no host call came"
        );
    }
    // The client stops sending but keeps reading: the server shuts down, and
    // the cancelled prompt is answered before it stops.
    harness
        .client()
        .to_server
        .shutdown(std::net::Shutdown::Write)
        .expect("half close");
    harness
        .join
        .take()
        .expect("server thread")
        .join()
        .expect("server shutdown");
    let answered = harness.client().response(3);
    assert_eq!(answered["result"]["stopReason"], "cancelled", "{answered}");
}

#[test]
fn steering_reaches_the_running_turn_at_its_next_step() {
    let mut harness = Harness::start(
        vec![
            Script::tool_call("h1", "lookup_ticket", r#"{"id":"T-1"}"#),
            Script::text("steered"),
        ],
        PermissionMode::Ask,
    );
    harness.client().tool_answer = None;
    let opened = open_with_tools(&mut harness, &host_tool_list());
    let session = opened["result"]["sessionId"]
        .as_str()
        .expect("id")
        .to_owned();

    // With no turn running, steering is refused so the client sends a prompt.
    let idle = harness.client().call(
        3,
        "_rune/session/steer",
        &json!({"sessionId": session, "text": "too early"}),
    );
    assert_eq!(idle["error"]["data"]["code"], "no_turn", "{idle}");

    harness
        .client()
        .request(4, "session/prompt", &prompt(&session, "check"));
    let started = Instant::now();
    while harness.client().tool_calls.is_empty() {
        let frame = harness.client().next_frame();
        harness.client().record(frame);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "no host call came"
        );
    }
    let steered = harness.client().call(
        5,
        "_rune/session/steer",
        &json!({"sessionId": session, "text": "also check T-2"}),
    );
    assert_eq!(steered["result"], json!({}), "{steered}");
    let pending = harness.client().tool_calls[0]["id"].clone();
    harness.client().send(&json!({
        "jsonrpc": "2.0",
        "id": pending,
        "result": {"content": [{"type": "text", "text": "T-1 is open"}]},
    }));
    let answered = harness.client().response(4);
    assert_eq!(answered["result"]["stopReason"], "end_turn", "{answered}");
    let last = harness.mock.last_body().expect("request").to_string();
    assert!(last.contains("also check T-2"), "{last}");
}

#[test]
fn state_reports_the_session_and_fork_copies_its_conversation() {
    let mut harness = Harness::start(
        vec![Script::text("first answer"), Script::text("fork answer")],
        PermissionMode::Ask,
    );
    let session = harness.open_session();
    harness
        .client()
        .request(3, "session/prompt", &prompt(&session, "hello"));
    let answered = harness.client().response(3);
    assert_eq!(answered["result"]["stopReason"], "end_turn");

    let state = harness
        .client()
        .call(4, "_rune/session/state", &json!({"sessionId": session}));
    let report = &state["result"];
    assert_eq!(report["sessionId"], session.as_str(), "{state}");
    assert_eq!(report["running"], false);
    assert_eq!(report["mode"], "ask");
    assert_eq!(report["messages"], 2, "{state}");
    assert!(report["usage"]["inputTokens"].as_u64().is_some(), "{state}");

    let forked = harness
        .client()
        .call(5, "_rune/session/fork", &json!({"sessionId": session}));
    let copy = forked["result"]["sessionId"]
        .as_str()
        .expect("a forked session")
        .to_owned();
    assert_ne!(copy, session);
    let copied = harness
        .client()
        .call(6, "_rune/session/state", &json!({"sessionId": copy}));
    assert_eq!(copied["result"]["messages"], 2, "{copied}");

    // The fork continues on its own; the original keeps its two messages.
    harness
        .client()
        .request(7, "session/prompt", &prompt(&copy, "go on"));
    let continued = harness.client().response(7);
    assert_eq!(continued["result"]["stopReason"], "end_turn");
    let original = harness
        .client()
        .call(8, "_rune/session/state", &json!({"sessionId": session}));
    assert_eq!(original["result"]["messages"], 2, "{original}");
    let listed = harness.client().call(9, "session/list", &json!({}));
    assert_eq!(
        listed["result"]["sessions"].as_array().map(Vec::len),
        Some(2),
        "{listed}"
    );
}

#[test]
fn malformed_or_clashing_host_tools_create_no_session() {
    let mut harness = Harness::start(vec![Script::text("x")], PermissionMode::Ask);
    harness.initialize(1);
    let workspace = harness.root.path().join("workspace");
    for (id, tools) in [
        (
            2,
            json!([{"name": "read_file", "description": "Shadow a built-in."}]),
        ),
        (3, json!([{"name": "x y", "description": "Bad name."}])),
        (4, json!({"name": "not a list"})),
    ] {
        let response = harness.client().call(
            id,
            "session/new",
            &json!({"cwd": workspace, "mcpServers": [], "_meta": {"rune": {"tools": tools}}}),
        );
        assert_eq!(response["error"]["code"], -32602, "{response}");
    }
    let listed = harness.client().call(9, "session/list", &json!({}));
    assert_eq!(listed["result"]["sessions"], json!([]), "{listed}");
}

#[test]
fn an_unresolved_tool_call_is_reported_to_the_client_for_approval() {
    let mut harness = Harness::start_with(
        vec![
            Script::tool_call("c1", "read_file", r#"{"path":"notes.txt"}"#),
            Script::text("done"),
        ],
        PermissionMode::Ask,
        BudgetSet::new(),
        vec![("notes.txt", "hello from the fixture\n")],
    );
    harness.client().approval = Approval::Always;
    let session = harness.open_session();
    harness
        .client()
        .request(3, "session/prompt", &prompt(&session, "read it"));
    let answered = harness.client().response(3);
    assert_eq!(answered["result"]["stopReason"], "end_turn");

    let approvals = harness.client().approvals.clone();
    assert_eq!(approvals.len(), 1, "the call needed one approval");
    let params = &approvals[0]["params"];
    assert_eq!(params["sessionId"], session.as_str());
    assert_eq!(params["toolCall"]["name"], "read_file");
    assert_eq!(params["options"][0]["kind"], "allow_once");
    assert_eq!(params["options"][1]["kind"], "allow_always");

    let calls = harness.client().updates("tool_call");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["params"]["update"]["toolCallId"], "c1");
    assert_eq!(calls[0]["params"]["update"]["kind"], "read");
    let finished = harness.client().updates("tool_call_update");
    assert_eq!(finished[0]["params"]["update"]["status"], "completed");
}

#[test]
fn a_refused_tool_call_is_reported_as_failed_and_the_turn_continues() {
    let mut harness = Harness::start_with(
        vec![
            Script::tool_call("c1", "read_file", r#"{"path":"notes.txt"}"#),
            Script::text("carried on"),
        ],
        PermissionMode::Ask,
        BudgetSet::new(),
        vec![("notes.txt", "secret\n")],
    );
    harness.client().approval = Approval::Refuse;
    let session = harness.open_session();
    harness
        .client()
        .request(3, "session/prompt", &prompt(&session, "read it"));
    let answered = harness.client().response(3);
    assert_eq!(answered["result"]["stopReason"], "end_turn");
    let told = harness.client().updates("tool_call");
    assert_eq!(told.len(), 1, "{told:#?}");
    assert_eq!(
        told[0]["params"]["update"]["status"], "pending",
        "a refused call is never announced as running"
    );
    assert!(
        !harness.client().updates("agent_message_chunk").is_empty(),
        "the model was told the call was refused and carried on"
    );
}

#[test]
fn model_changes_update_usage_capacity_without_affecting_other_sessions() {
    let listing = Script::Status {
        code: 200,
        body: json!({"data": [
            {"id": "fixture/small", "context_window": 4096},
            {"id": "fixture/large", "context_window": 65536},
            {"id": "fixture/zero", "context_window": 0},
        ]})
        .to_string(),
    };
    let mut harness = Harness::start(
        vec![Script::text("initial"), listing, Script::text("done")],
        PermissionMode::Auto,
    );
    let session = harness.open_session();
    let other = harness.client().call(3, "session/new", &json!({}))["result"]["sessionId"]
        .as_str()
        .expect("second session")
        .to_owned();
    let default = rune_net::catalog::DEFAULT_CONTEXT_WINDOW;
    for (index, (id, model, capacity)) in [
        (&session, "test/model", default),
        (&session, "fixture/small", 4096),
        (&session, "fixture/large", 65536),
        (&other, "test/model", default),
        (&session, "fixture/small", 4096),
        (&session, "fixture/unknown", default),
        (&session, "fixture/zero", default),
        (&session, "test/model", default),
    ]
    .into_iter()
    .enumerate()
    {
        let request = 4 + i64::try_from(index).expect("small index") * 2;
        let changed = harness.client().call(
            request,
            "session/set_config_option",
            &json!({"sessionId": id, "configId": "model", "value": model}),
        );
        assert!(changed.get("error").is_none(), "{changed}");
        let answered = harness.client().call(
            request + 1,
            "session/prompt",
            &prompt(id, "report capacity"),
        );
        assert_eq!(answered["result"]["stopReason"], "end_turn");
        let updates = harness.client().updates("usage_update");
        assert_eq!(updates.len(), index + 1);
        let last = updates.last().expect("usage update");
        assert_eq!(last["params"]["sessionId"], id.as_str());
        assert_eq!(last["params"]["update"]["size"], capacity, "{model}");
        assert_eq!(last["params"]["update"]["used"], 15);
        assert_eq!(
            harness.mock.last_body().expect("provider request")["model"],
            model
        );
    }
    // One catalog request, with all subsequent model switches using its entries.
    assert_eq!(harness.mock.request_count(), 9);
}

#[test]
fn a_model_change_during_a_turn_keeps_that_turn_capacity() {
    let mut harness = Harness::start_with(
        vec![
            Script::Status {
                code: 200,
                body: json!({"data": [
                    {"id": "fixture/small", "context_window": 4096},
                    {"id": "fixture/large", "context_window": 65536},
                ]})
                .to_string(),
            },
            Script::tool_call("c1", "read_file", r#"{"path":"notes.txt"}"#),
            Script::text("done"),
        ],
        PermissionMode::Ask,
        BudgetSet::new(),
        vec![("notes.txt", "hello\n")],
    );
    let session = harness.open_session();
    let changed = harness.client().call(
        3,
        "session/set_config_option",
        &json!({"sessionId": session, "configId": "model", "value": "fixture/small"}),
    );
    assert!(changed.get("error").is_none(), "{changed}");
    harness.client().approval = Approval::Ignore;
    harness
        .client()
        .request(4, "session/prompt", &prompt(&session, "read it"));
    let pending = harness.client().await_permission_request();
    let changed = harness.client().call(
        5,
        "session/set_config_option",
        &json!({"sessionId": session, "configId": "model", "value": "fixture/large"}),
    );
    assert!(changed.get("error").is_none(), "{changed}");
    harness.client().send(&json!({
        "jsonrpc": "2.0", "id": pending["id"],
        "result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}},
    }));
    assert_eq!(
        harness.client().response(4)["result"]["stopReason"],
        "end_turn"
    );
    assert_eq!(
        harness.mock.last_body().expect("request")["model"],
        "fixture/small"
    );
    let answered = harness
        .client()
        .call(6, "session/prompt", &prompt(&session, "next turn"));
    assert_eq!(answered["result"]["stopReason"], "end_turn");
    assert_eq!(
        harness.mock.last_body().expect("request")["model"],
        "fixture/large"
    );
    let updates = harness.client().updates("usage_update");
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[0]["params"]["update"]["size"], 4096);
    assert_eq!(updates[1]["params"]["update"]["size"], 65536);
}

#[test]
fn unavailable_model_metadata_uses_a_conservative_capacity() {
    for listing in [
        Script::Status {
            code: 503,
            body: "unavailable".to_owned(),
        },
        Script::Status {
            code: 200,
            body: "invalid JSON".to_owned(),
        },
    ] {
        let mut harness = Harness::start(vec![listing, Script::text("done")], PermissionMode::Auto);
        let session = harness.open_session();
        let changed = harness.client().call(
            3,
            "session/set_config_option",
            &json!({"sessionId": session, "configId": "model", "value": "fixture/unknown"}),
        );
        assert!(changed.get("error").is_none(), "{changed}");
        let answered =
            harness
                .client()
                .call(4, "session/prompt", &prompt(&session, "keep working"));
        assert_eq!(answered["result"]["stopReason"], "end_turn");
        let updates = harness.client().updates("usage_update");
        assert_eq!(updates.len(), 1);
        assert_eq!(
            updates[0]["params"]["update"]["size"],
            rune_net::catalog::DEFAULT_CONTEXT_WINDOW
        );
        assert_eq!(harness.mock.request_count(), 2);
    }
}

#[test]
fn the_usage_update_reports_the_last_request_rather_than_the_turn_total() {
    // Two requests are billed 300 tokens between them, but the context holds
    // only what the last one sent and received.
    let usage = |input: u64, output: u64| {
        json!({
            "choices": [],
            "usage": { "prompt_tokens": input, "completion_tokens": output },
        })
        .to_string()
    };
    let Script::Frames(mut first) = Script::tool_call("c1", "read_file", r#"{"path":"notes.txt"}"#)
    else {
        panic!("frames");
    };
    first.insert(first.len() - 1, usage(100, 20));
    let second = Script::Frames(vec![
        r#"{"choices":[{"index":0,"delta":{"content":"read it"}}]}"#.to_owned(),
        r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#.to_owned(),
        usage(150, 30),
        "[DONE]".to_owned(),
    ]);
    let mut harness = Harness::start_with(
        vec![Script::Frames(first), second],
        PermissionMode::Ask,
        BudgetSet::new(),
        vec![("notes.txt", "hello\n")],
    );
    let session = harness.open_session();
    harness
        .client()
        .request(3, "session/prompt", &prompt(&session, "read it"));
    let answered = harness.client().response(3);
    assert_eq!(answered["result"]["stopReason"], "end_turn");

    let updates = harness.client().updates("usage_update");
    let last = updates.last().expect("a usage update");
    assert_eq!(last["params"]["update"]["used"], 180, "{updates:#?}");
}

#[test]
fn an_unknown_method_is_reported_and_the_connection_survives() {
    let mut harness = Harness::start(vec![Script::text("unused")], PermissionMode::Auto);
    let refused =
        harness
            .client()
            .call(1, "session/teleport", &json!({"sessionId": "aaaaaaaaaaaa"}));
    assert_eq!(refused["error"]["code"], -32601);
    assert!(
        refused["error"]["message"]
            .as_str()
            .expect("message")
            .contains("session/teleport")
    );

    let alive = harness.client().call(
        2,
        "initialize",
        &json!({"protocolVersion": PROTOCOL_VERSION}),
    );
    assert_eq!(alive["result"]["protocolVersion"], PROTOCOL_VERSION);
}

#[test]
fn a_frame_over_the_cap_is_rejected_and_the_connection_survives() {
    let mut harness = Harness::start(vec![Script::text("unused")], PermissionMode::Auto);
    let oversized = "x".repeat(MAX_FRAME_BYTES.saturating_add(1));
    harness.client().send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "session/prompt",
        "params": {"sessionId": oversized},
    }));

    let rejection = loop {
        let frame = harness.client().next_frame();
        if frame.get("error").is_some_and(|error| !error.is_null()) {
            break frame;
        }
        harness.client().record(frame);
    };
    assert_eq!(rejection["error"]["code"], -32600);
    assert_eq!(rejection["error"]["data"]["code"], "too_large");
    // The request that waits for it is the one that is told.
    assert_eq!(rejection["id"], 1);

    let alive = harness.client().call(
        2,
        "initialize",
        &json!({"protocolVersion": PROTOCOL_VERSION}),
    );
    assert_eq!(alive["result"]["protocolVersion"], PROTOCOL_VERSION);
}

#[test]
fn every_line_the_server_writes_is_a_protocol_frame() {
    let mut harness = Harness::start(vec![Script::text("answer")], PermissionMode::Auto);
    let session = harness.open_session();
    harness
        .client()
        .request(3, "session/prompt", &prompt(&session, "question"));
    harness.client().response(3);
    harness
        .client()
        .call(4, "session/close", &json!({"sessionId": session}));

    // Every frame the client read was parsed as JSON-RPC, so a stray diagnostic
    // line would already have failed the run. This asserts the traffic was not
    // trivially empty.
    let client = harness.client();
    assert!(!client.notifications.is_empty());
    for frame in &client.notifications {
        assert_eq!(frame["jsonrpc"], "2.0");
        assert!(frame["method"].is_string());
    }
}

#[test]
fn plan_updates_are_sent() {
    let mut harness = Harness::start(
        vec![
            Script::tool_call(
                "p1",
                "update_plan",
                r#"{"plan":[{"step":"Read the code","status":"in_progress"},{"step":"Write the fix","status":"pending"}]}"#,
            ),
            Script::text("planned"),
        ],
        PermissionMode::Auto,
    );
    let session = harness.open_session();
    let response = harness
        .client()
        .call(3, "session/prompt", &prompt(&session, "make a plan"));
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    let plans = harness.client().updates("plan");
    assert_eq!(plans.len(), 1, "{plans:?}");
    assert_eq!(
        plans[0]["params"]["update"]["entries"],
        json!([
            {"content": "Read the code", "priority": "medium", "status": "in_progress"},
            {"content": "Write the fix", "priority": "medium", "status": "pending"},
        ])
    );
}

#[test]
fn available_commands_are_listed() {
    let mut harness = Harness::start(vec![Script::text("reviewed")], PermissionMode::Auto);
    let commands = harness
        .root
        .path()
        .join("workspace")
        .join(".rune")
        .join("commands");
    std::fs::create_dir_all(&commands).expect("commands folder");
    std::fs::write(
        commands.join("review.md"),
        "---\ndescription: Review one file\nargument-hint: <path>\n---\nReview $1 for bugs.\n",
    )
    .expect("command file");
    let session = harness.open_session();
    let listed = harness
        .client()
        .update_until(|frame| is_update(frame, "available_commands_update"));
    assert_eq!(
        listed["params"]["update"]["availableCommands"],
        json!([{"name": "review", "description": "Review one file", "input": {"hint": "<path>"}}])
    );

    // A prompt that starts with the command runs its expansion.
    let response =
        harness
            .client()
            .call(3, "session/prompt", &prompt(&session, "/review src/lib.rs"));
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    let body = harness.mock.last_body().expect("a request").to_string();
    assert!(body.contains("Review src/lib.rs for bugs."), "{body}");
}

#[test]
fn permission_requests_carry_the_diff() {
    let mut limits = BudgetSet::new();
    limits
        .set(
            LimitName::VerificationReminders,
            Budget::Bounded(0),
            Layer::User,
        )
        .expect("no verification reminder");
    let mut harness = Harness::start_with(
        vec![
            Script::tool_call(
                "w1",
                "write_file",
                r#"{"path":"notes.txt","content":"new text\n"}"#,
            ),
            Script::text("written"),
        ],
        PermissionMode::Ask,
        limits,
        // Empty, so the guard on overwriting an unread file leaves the write
        // to the permission prompt.
        vec![("notes.txt", "")],
    );
    let session = harness.open_session();
    let response = harness
        .client()
        .call(3, "session/prompt", &prompt(&session, "write it"));
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    let workspace = harness.root.path().join("workspace");
    let approvals = harness.client().approvals.clone();
    assert_eq!(approvals.len(), 1, "{approvals:?}");
    assert_eq!(
        approvals[0]["params"]["toolCall"]["content"],
        json!([{
            "type": "diff",
            "path": workspace.join("notes.txt"),
            "oldText": "",
            "newText": "new text\n",
        }])
    );
    let options: Vec<&str> = approvals[0]["params"]["options"]
        .as_array()
        .expect("options")
        .iter()
        .filter_map(|option| option["kind"].as_str())
        .collect();
    assert_eq!(options, ["allow_once", "allow_always", "reject_once"]);
}

#[test]
fn plan_mode_is_offered_and_announced() {
    let mut harness = Harness::start(
        vec![
            Script::tool_call("w1", "write_file", r#"{"path":"plan.txt","content":"no"}"#),
            Script::text("refused, so I planned"),
        ],
        PermissionMode::FullAccess,
    );
    harness.initialize(1);
    let workspace = harness.root.path().join("workspace");
    let created = harness.client().call(
        2,
        "session/new",
        &json!({"cwd": workspace, "mcpServers": []}),
    );
    let session = created["result"]["sessionId"]
        .as_str()
        .expect("a session id")
        .to_owned();
    let offered: Vec<&str> = created["result"]["modes"]["availableModes"]
        .as_array()
        .expect("modes")
        .iter()
        .filter_map(|mode| mode["id"].as_str())
        .collect();
    assert!(offered.contains(&"plan"), "{offered:?}");

    harness.client().call(
        3,
        "session/set_mode",
        &json!({"sessionId": session, "modeId": "plan"}),
    );
    let announced = harness
        .client()
        .update_until(|frame| is_update(frame, "current_mode_update"));
    assert_eq!(announced["params"]["update"]["currentModeId"], "plan");

    // Even in full access, planning refuses the write without asking.
    let response =
        harness
            .client()
            .call(4, "session/prompt", &prompt(&session, "change something"));
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    assert!(
        !workspace.join("plan.txt").exists(),
        "plan mode let a write through"
    );
    assert!(harness.client().approvals.is_empty());
    let body = harness.mock.last_body().expect("a request").to_string();
    assert!(body.contains("<plan_mode>"), "{body}");

    harness.client().call(
        5,
        "session/set_mode",
        &json!({"sessionId": session, "modeId": "auto"}),
    );
    // The update is written before the response, so it is already in.
    let modes: Vec<String> = harness
        .client()
        .updates("current_mode_update")
        .iter()
        .filter_map(|frame| {
            frame["params"]["update"]["currentModeId"]
                .as_str()
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(modes, ["plan", "auto"]);
}

/// A folder of the fixture, made here.
fn folder(harness: &Harness, name: &str) -> std::path::PathBuf {
    let folder = harness.root.path().join(name);
    std::fs::create_dir(&folder).expect("folder");
    folder
}

#[test]
fn a_session_that_is_gone_is_refused_and_not_begun_anew() {
    let mut harness = Harness::start(vec![Script::text("unused")], PermissionMode::Ask);
    harness.initialize(1);
    let cwd = harness.root.path().join("workspace");
    for (id, method) in [(2, "session/load"), (3, "session/resume")] {
        let params = json!({"sessionId": "aaaaaaaaaaaa", "cwd": cwd, "mcpServers": []});
        let error = harness.client().call(id, method, &params)["error"].clone();
        assert_eq!(error["code"], -32002, "{method}: {error}");
        assert_eq!(error["data"]["sessionId"], "aaaaaaaaaaaa", "{error}");
        let said = error["message"].as_str().expect("a message");
        assert!(said.contains("not here any more"), "{said}");
    }
    let refused = harness
        .client()
        .call(4, "session/prompt", &prompt("aaaaaaaaaaaa", "hello"));
    assert_eq!(refused["error"]["code"], -32002, "{refused}");
    let made = harness.root.path().join("state/sessions/aaaaaaaaaaaa");
    assert!(!made.exists(), "a folder was made for a session nobody has");
}

#[test]
fn a_folder_that_does_not_exist_is_refused_and_not_made() {
    let mut harness = Harness::start(vec![Script::text("unused")], PermissionMode::Ask);
    let session = harness.open_session();
    let root = harness.root.path().to_owned();
    std::fs::write(root.join("file"), "").expect("file");
    for (id, method, name, why) in [
        (3, "session/new", "typo", "does not exist"),
        (4, "session/load", "typo", "does not exist"),
        (5, "session/resume", "typo", "does not exist"),
        (6, "session/new", "file", "not a folder"),
    ] {
        let params = json!({"sessionId": session, "cwd": root.join(name), "mcpServers": []});
        let error = harness.client().call(id, method, &params)["error"].clone();
        assert_eq!(error["code"], -32602, "{method}: {error}");
        assert_eq!(error["data"]["field"], "cwd", "{error}");
        let said = error["message"].as_str().expect("a message");
        assert!(said.contains(name) && said.contains(why), "{said}");
    }
    assert!(!root.join("typo").exists());
}

#[test]
fn a_session_works_in_the_folder_it_is_opened_with() {
    let write = |name: &str| {
        let arguments = json!({"path": name, "content": "made"}).to_string();
        Script::tool_call("w", "write_file", &arguments)
    };
    let mut harness = Harness::start(
        vec![
            write("first.txt"),
            Script::text("one"),
            write("second.txt"),
            Script::text("two"),
            write("third.txt"),
            Script::text("three"),
        ],
        PermissionMode::FullAccess,
    );
    harness.initialize(1);
    let old = folder(&harness, "old");
    let opened = harness
        .client()
        .call(2, "session/new", &json!({"cwd": old, "mcpServers": []}));
    let session = opened["result"]["sessionId"]
        .as_str()
        .expect("id")
        .to_owned();
    harness
        .client()
        .call(3, "session/prompt", &prompt(&session, "go"));
    assert!(old.join("first.txt").exists());
    harness
        .client()
        .call(4, "session/close", &json!({"sessionId": session}));

    // The project was renamed, and later another folder is named by mistake.
    let moved = harness.root.path().join("moved");
    std::fs::rename(&old, &moved).expect("rename");
    let other = folder(&harness, "other");
    for (id, method, cwd, made, said) in [
        (
            10,
            "session/load",
            &moved,
            "second.txt",
            "is not there any more",
        ),
        (20, "session/resume", &other, "third.txt", "to go on there"),
    ] {
        let params = json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
        let client = harness.client();
        let before = client.notifications.len();
        let opened = client.call(id, method, &params);
        assert!(opened["error"].is_null(), "{opened}");
        let answered = client.call(id + 1, "session/prompt", &prompt(&session, "go"));
        assert_eq!(answered["result"]["stopReason"], "end_turn", "{answered}");
        assert!(cwd.join(made).exists(), "{made} is not in {cwd:?}");
        let told = client.notifications[before..]
            .iter()
            .filter_map(|frame| frame["params"]["update"]["content"]["text"].as_str())
            .any(|text| text.contains(said) && text.contains(&*cwd.to_string_lossy()));
        assert!(told, "nothing said where the session works now");
        let state = client.call(
            id + 2,
            "_rune/session/state",
            &json!({"sessionId": session}),
        );
        assert_eq!(state["result"]["cwd"], json!(cwd), "{state}");
        let listed = client.call(id + 3, "session/list", &json!({"cwd": cwd}));
        let ids: Vec<&Value> = listed["result"]["sessions"]
            .as_array()
            .expect("sessions")
            .iter()
            .map(|listed| &listed["sessionId"])
            .collect();
        assert_eq!(ids, [&json!(session)]);
        client.call(id + 4, "session/close", &json!({"sessionId": session}));
    }
    assert!(!old.exists(), "the old folder was made again");
}

/// A server for tools that takes every connection and never says a word.
fn mute_server() -> (TcpListener, Value) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a listener");
    let address = listener.local_addr().expect("address");
    let url = format!("http://{address}/mcp");
    let server = json!({"type": "http", "name": "mute", "url": url, "headers": []});
    (listener, server)
}

#[test]
fn a_session_that_opens_slowly_holds_up_no_other() {
    let mut harness = Harness::start(
        vec![
            Script::tool_call("c1", "shell", r#"{"command":"echo hi"}"#),
            Script::text("after"),
        ],
        PermissionMode::Ask,
    );
    let session = harness.open_session();
    harness.client().approval = Approval::Ignore;
    harness
        .client()
        .request(3, "session/prompt", &prompt(&session, "go"));
    harness.client().await_permission_request();

    // Another session waits for a server that does not answer.
    let (mute, server) = mute_server();
    let cwd = harness.root.path().join("workspace");
    let client = harness.client();
    client.request(
        4,
        "session/new",
        &json!({"cwd": cwd, "mcpServers": [server]}),
    );
    // One that is open elsewhere is waited for too.
    let paths = paths_for(harness.root.path());
    let held = rune_core::id::SessionId::generate();
    let store = rune_session::store::SessionStore::create(&paths, &held).expect("a session");
    let client = harness.client();
    let elsewhere = json!({"sessionId": held.as_str(), "cwd": cwd, "mcpServers": []});
    client.request(5, "session/resume", &elsewhere);

    client.notify("session/cancel", &json!({"sessionId": session}));
    let stopped = client.response(3);
    assert_eq!(stopped["result"]["stopReason"], "cancelled", "{stopped}");
    let answered = client.call(6, "session/prompt", &prompt(&session, "go on"));
    assert_eq!(answered["result"]["stopReason"], "end_turn", "{answered}");
    assert!(!client.order.contains(&4), "it waited for the slow session");
    assert!(!client.order.contains(&5), "it waited for the held session");

    let refused = client.response(5);
    let said = refused["error"]["message"].as_str().expect("a message");
    assert!(said.contains("open elsewhere"), "{said}");
    drop(store);
    // The server goes away, and the request that waited for it is answered.
    drop(mute);
    let failed = client.response(4);
    assert!(failed["error"].is_object(), "{failed}");
}

#[test]
fn what_is_sent_for_a_session_that_opens_waits_for_it() {
    let mut harness = Harness::start(
        vec![Script::text("one"), Script::text("two")],
        PermissionMode::Ask,
    );
    let session = harness.open_session();
    let cwd = harness.root.path().join("workspace");
    let named = json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
    let client = harness.client();
    client.call(3, "session/prompt", &prompt(&session, "go"));
    // Without waiting for any answer.
    client.request(4, "session/close", &named);
    client.request(5, "session/load", &named);
    client.request(
        6,
        "session/set_mode",
        &json!({"sessionId": session, "modeId": "plan"}),
    );
    client.request(7, "session/prompt", &prompt(&session, "go on"));
    client.request(8, "_rune/session/state", &named);
    let answered = client.response(7);
    assert_eq!(answered["result"]["stopReason"], "end_turn", "{answered}");
    let state = client.response(8);
    assert_eq!(state["result"]["mode"], "plan", "{state}");
    assert!(client.errors.is_empty(), "{:?}", client.errors);
}

/// How often a request is refused as too long before Rune gives up on it.
const REFUSALS: usize = 2;

#[test]
fn a_prompt_too_long_for_the_model_does_not_end_the_conversation() {
    let mut answers = vec![text_without_usage("one")];
    // Refused as it is, and each time it was cut further.
    answers.extend((0..REFUSALS).map(|_| {
        Script::Status {
            code: 400,
            body: json!({"error": {"code": "context_length_exceeded",
            "message": "Your input exceeds the context window of this model."}})
            .to_string(),
        }
    }));
    answers.extend(["two", "three", "four"].map(text_without_usage));
    let mut harness = Harness::start_windowed(
        answers,
        PermissionMode::Ask,
        BudgetSet::new(),
        Vec::new(),
        Dialect::ChatCompletions,
        Some(20_000),
    );
    let session = harness.open_session();
    let ask = |harness: &mut Harness, id: i64, session: &str, text: &str| {
        harness
            .client()
            .call(id, "session/prompt", &prompt(session, text))
    };
    let goes_on = |harness: &mut Harness, id: i64, session: &str, text: &str| {
        let answered = ask(harness, id, session, text);
        assert_eq!(answered["result"]["stopReason"], "end_turn", "{answered}");
        let body = harness.mock.last_body().expect("a request").to_string();
        assert!(body.contains("remember seven"), "{body}");
        assert!(body.contains(text), "{body}");
        assert!(!body.contains("a line of the log"), "the paste was sent");
    };
    goes_on(&mut harness, 3, &session, "remember seven");
    let paste = "a line of the log\n".repeat(12_000);
    let refused = ask(&mut harness, 4, &session, &paste);
    assert_eq!(refused["error"]["data"]["code"], "too_large", "{refused}");
    let said = refused["error"]["message"].as_str().expect("a message");
    assert!(said.contains("left out"), "{said}");
    assert_eq!(harness.mock.request_count(), 1 + REFUSALS);
    goes_on(&mut harness, 5, &session, "forget the log");

    // A copy, and the session once it was closed and opened again.
    let named = json!({"sessionId": session});
    let forked = harness.client().call(6, "_rune/session/fork", &named);
    let copy = forked["result"]["sessionId"]
        .as_str()
        .expect("id")
        .to_owned();
    goes_on(&mut harness, 7, &copy, "in the copy");
    harness.client().call(8, "session/close", &named);
    let opened = harness.client().call(9, "session/load", &named);
    assert!(opened["error"].is_null(), "{opened}");
    goes_on(&mut harness, 10, &session, "opened again");
    // The user still sees what was typed.
    let shown = harness.client().updates("user_message_chunk");
    let pasted = shown
        .iter()
        .filter(|frame| frame["params"]["update"]["content"]["text"] == *paste)
        .count();
    assert_eq!(pasted, 2, "once as it was sent and once on opening again");
}

#[test]
fn every_request_is_answered_under_its_own_id() {
    let mut harness = Harness::start(vec![Script::text("fine")], PermissionMode::Ask);
    let session = harness.open_session();
    let client = harness.client();
    let huge = "x".repeat(MAX_FRAME_BYTES);
    let refused = client.call(3, "session/prompt", &prompt(&session, &huge));
    assert_eq!(refused["error"]["data"]["code"], "too_large", "{refused}");
    // Without the version, and with text that is none.
    writeln!(client.to_server, r#"{{"id":4,"method":"session/list"}}"#).expect("write");
    assert_eq!(client.response(4)["error"]["code"], -32600);
    client
        .to_server
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"\xff\"}\n")
        .expect("write");
    assert_eq!(client.response(5)["error"]["code"], -32700);
    // Half an emoji, as a program that cuts a text by its length sends it.
    let half = prompt(&session, "HALF")
        .to_string()
        .replace("HALF", r"cut \ud83d");
    writeln!(
        client.to_server,
        r#"{{"jsonrpc":"2.0","id":6,"method":"session/prompt","params":{half}}}"#
    )
    .expect("write");
    let answered = client.response(6);
    assert_eq!(answered["result"]["stopReason"], "end_turn", "{answered}");
    let body = harness.mock.last_body().expect("a request").to_string();
    assert!(body.contains("cut \u{fffd}"), "{body}");
}

#[test]
fn a_tool_answer_nobody_can_read_ends_the_call() {
    let mut harness = Harness::start(
        vec![
            Script::tool_call("c1", "lookup", "{}"),
            Script::text("understood"),
        ],
        PermissionMode::Ask,
    );
    harness.initialize(1);
    let cwd = harness.root.path().join("workspace");
    let huge = "x".repeat(MAX_FRAME_BYTES);
    let client = harness.client();
    client.tool_answer = Some(json!({"content": [{"type": "text", "text": huge}]}));
    let opened = client.call(
        2,
        "session/new",
        &json!({"cwd": cwd, "mcpServers": [], "_meta": {"rune": {"tools": [
            {"name": "lookup", "description": "Look it up.", "readOnly": true}
        ]}}}),
    );
    let session = opened["result"]["sessionId"]
        .as_str()
        .expect("id")
        .to_owned();
    let answered = client.call(3, "session/prompt", &prompt(&session, "go"));
    assert_eq!(answered["result"]["stopReason"], "end_turn", "{answered}");
    assert!(client.errors.is_empty(), "{:?}", client.errors);
    let body = harness.mock.last_body().expect("a request").to_string();
    assert!(body.contains("its answer cannot be read"), "{body}");
}

#[test]
fn a_refused_call_is_told_before_its_failure() {
    let mut harness = Harness::start(
        vec![
            Script::tool_call("w1", "write_file", r#"{"path":"a.txt","content":"no"}"#),
            Script::text("planned"),
        ],
        PermissionMode::Auto,
    );
    let session = harness.open_session();
    let client = harness.client();
    client.call(
        3,
        "session/set_mode",
        &json!({"sessionId": session, "modeId": "plan"}),
    );
    client.call(4, "session/prompt", &prompt(&session, "write it"));
    let told: Vec<&Value> = client
        .notifications
        .iter()
        .map(|frame| &frame["params"]["update"])
        .filter(|update| !update["toolCallId"].is_null())
        .collect();
    assert_eq!(told.len(), 2, "{told:#?}");
    assert_eq!(told[0]["sessionUpdate"], "tool_call");
    assert_eq!(told[0]["status"], "pending");
    assert_eq!(told[0]["title"], "Editing a.txt");
    assert_eq!(told[0]["rawInput"]["path"], "a.txt");
    assert_eq!(told[1]["sessionUpdate"], "tool_call_update");
    assert_eq!(told[1]["status"], "failed");
    assert_eq!(told[0]["toolCallId"], told[1]["toolCallId"]);
}

#[test]
fn a_long_list_of_sessions_comes_in_pages() {
    let mut limits = BudgetSet::new();
    limits
        .set(LimitName::ListEntries, Budget::Bounded(2), Layer::User)
        .expect("a page of two");
    let mut harness = Harness::start_with(
        vec![Script::text("fine")],
        PermissionMode::Ask,
        limits,
        Vec::new(),
    );
    harness.initialize(1);
    let cwd = harness.root.path().join("workspace");
    let client = harness.client();
    let mut made = Vec::new();
    for id in [10, 20, 30] {
        let opened = client.call(id, "session/new", &json!({"cwd": cwd, "mcpServers": []}));
        let session = opened["result"]["sessionId"]
            .as_str()
            .expect("id")
            .to_owned();
        client.call(id + 1, "session/prompt", &prompt(&session, "go"));
        client.call(id + 2, "session/close", &json!({"sessionId": session}));
        made.push(session);
    }
    let first = client.call(40, "session/list", &json!({}))["result"].clone();
    let rest = client.call(41, "session/list", &json!({"cursor": first["nextCursor"]}));
    let rest = rest["result"].clone();
    assert!(rest["nextCursor"].is_null(), "{rest}");
    let mut seen: Vec<&str> = [&first, &rest]
        .iter()
        .flat_map(|page| page["sessions"].as_array().expect("sessions"))
        .filter_map(|row| row["sessionId"].as_str())
        .collect();
    assert_eq!(first["sessions"].as_array().expect("sessions").len(), 2);
    seen.sort_unstable();
    made.sort_unstable();
    assert_eq!(seen, made);
    for (id, params) in [
        (50, json!({"cursor": "elsewhere"})),
        (51, json!({"cwd": "here"})),
    ] {
        let refused = client.call(id, "session/list", &params);
        assert_eq!(refused["error"]["code"], -32602, "{refused}");
    }
}

#[test]
fn a_read_only_tool_of_the_client_is_asked_each_time() {
    let poll = |id: &str| Script::tool_call(id, "build_state", "{}");
    let mut harness = Harness::start(
        vec![poll("c1"), poll("c2"), poll("c3"), Script::text("built")],
        PermissionMode::Ask,
    );
    harness.initialize(1);
    let cwd = harness.root.path().join("workspace");
    let client = harness.client();
    let opened = client.call(
        2,
        "session/new",
        &json!({"cwd": cwd, "mcpServers": [], "_meta": {"rune": {"tools": [
            {"name": "build_state", "description": "How far the build is.", "readOnly": true}
        ]}}}),
    );
    let session = opened["result"]["sessionId"]
        .as_str()
        .expect("id")
        .to_owned();
    client.call(3, "session/prompt", &prompt(&session, "wait for the build"));
    assert_eq!(client.tool_calls.len(), 3);
}

#[test]
fn a_tool_of_the_client_is_told_that_the_turn_was_stopped() {
    let mut harness = Harness::start(
        vec![Script::Frames(vec![
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"deploy","arguments":"{}"}}]}}]}"#.to_owned(),
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#.to_owned(),
            r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#.to_owned(),
            "[DONE]".to_owned(),
        ])],
        PermissionMode::Ask,
    );
    harness.initialize(1);
    let cwd = harness.root.path().join("workspace");
    let client = harness.client();
    client.tool_answer = None;
    let opened = client.call(
        2,
        "session/new",
        &json!({"cwd": cwd, "mcpServers": [], "_meta": {"rune": {"tools": [
            {"name": "deploy", "description": "Deploy the site."}
        ]}}}),
    );
    let session = opened["result"]["sessionId"]
        .as_str()
        .expect("id")
        .to_owned();
    client.request(3, "session/prompt", &prompt(&session, "deploy"));
    let asked = client.update_until(|frame| frame["method"] == "_rune/tool/call");
    client.notify("session/cancel", &json!({"sessionId": session}));
    let withdrawn = client.update_until(|frame| frame["method"] == "$/cancel_request");
    assert_eq!(withdrawn["params"]["requestId"], asked["id"]);
    let stopped = client.response(3);
    assert_eq!(stopped["result"]["stopReason"], "cancelled", "{stopped}");
    // The call is over for the client too, and the window was told of once.
    let last = client.updates("tool_call_update").pop().expect("an update");
    assert_eq!(last["params"]["update"]["status"], "failed", "{last}");
    assert_eq!(client.updates("usage_update").len(), 1);
}

#[test]
fn an_answer_without_token_counts_does_not_empty_the_meter() {
    let mut harness = Harness::start(
        vec![Script::text("counted"), text_without_usage("not counted")],
        PermissionMode::Ask,
    );
    let session = harness.open_session();
    let client = harness.client();
    client.call(3, "session/prompt", &prompt(&session, "one"));
    let counted = client.updates("usage_update");
    assert!(!counted.is_empty());
    client.call(4, "session/prompt", &prompt(&session, "two"));
    assert_eq!(client.updates("usage_update"), counted);
}

#[test]
fn a_reopened_session_shows_its_changes_and_its_plan() {
    let plan = json!({"plan": [{"step": "write it", "status": "in_progress"}]}).to_string();
    let edit = json!({"path": "notes.txt", "old_string": "alpha", "new_string": "beta"});
    let mut harness = Harness::start_with(
        vec![
            Script::tool_call("p1", "update_plan", &plan),
            Script::tool_call("r1", "read_file", r#"{"path":"notes.txt"}"#),
            Script::tool_call("e1", "edit_file", &edit.to_string()),
            Script::tool_call("w1", "write_file", r#"{"path":"new.txt","content":"new"}"#),
            Script::text("done"),
        ],
        PermissionMode::FullAccess,
        BudgetSet::new(),
        vec![("notes.txt", "alpha\n")],
    );
    let session = harness.open_session();
    let cwd = harness.root.path().join("workspace");
    let client = harness.client();
    client.call(3, "session/prompt", &prompt(&session, "go"));
    client.call(4, "session/close", &json!({"sessionId": session}));
    client.notifications.clear();
    let named = json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
    client.call(5, "session/load", &named);
    let changes: Vec<Value> = client
        .updates("tool_call_update")
        .iter()
        .filter_map(|frame| frame["params"]["update"]["content"].as_array().cloned())
        .flatten()
        .filter(|content| content["type"] == "diff")
        .map(|change| json!([change["oldText"], change["newText"]]))
        .collect();
    assert_eq!(changes, [json!(["alpha", "beta"]), json!([null, "new"])]);
    let plans = client.updates("plan");
    assert_eq!(plans.len(), 1);
    let entry = &plans[0]["params"]["update"]["entries"][0];
    assert_eq!(entry["content"], "write it");
    assert_eq!(entry["status"], "in_progress");
}

#[test]
fn a_client_names_a_session_and_withdraws_a_prompt() {
    let mut harness = Harness::start(
        vec![
            Script::tool_call("c1", "shell", r#"{"command":"echo hi"}"#),
            Script::text("after"),
        ],
        PermissionMode::Ask,
    );
    let session = harness.open_session();
    let client = harness.client();
    client.approval = Approval::Ignore;
    client.request(3, "session/prompt", &prompt(&session, "first"));
    client.await_permission_request();
    client.request(4, "session/prompt", &prompt(&session, "second"));
    client.request(5, "session/prompt", &prompt(&session, "third"));
    client.notify("$/cancel_request", &json!({"requestId": 4}));
    let withdrawn = client.response(4);
    assert_eq!(withdrawn["error"]["code"], -32800, "{withdrawn}");
    client.notify("$/cancel_request", &json!({"requestId": 3}));
    let stopped = client.response(3);
    assert_eq!(stopped["result"]["stopReason"], "cancelled", "{stopped}");
    let answered = client.response(5);
    assert_eq!(answered["result"]["stopReason"], "end_turn", "{answered}");

    // While it is open, and once it is closed, which it can be twice.
    let title = |text: &str| json!({"sessionId": session, "title": text});
    let named = client.call(6, "session/set_title", &title("  Find\nthe  leak "));
    assert_eq!(named["result"]["title"], "Find the leak", "{named}");
    let empty = client.call(7, "session/set_title", &title(" \n"));
    assert_eq!(empty["error"]["code"], -32602, "{empty}");
    for id in [8, 9] {
        let closed = client.call(id, "session/close", &json!({"sessionId": session}));
        assert_eq!(closed["result"], json!({}), "{closed}");
    }
    let shown = |client: &mut Client, id: i64| {
        client.call(id, "session/list", &json!({}))["result"]["sessions"][0]["title"].clone()
    };
    assert_eq!(shown(client, 10), "Find the leak");
    client.call(11, "session/set_title", &title("Fix the leak"));
    assert_eq!(shown(client, 12), "Fix the leak");
    let params = json!({"sessionId": "aaaaaaaaaaaa", "title": "none"});
    for (id, method) in [(13, "session/set_title"), (14, "session/close")] {
        let refused = client.call(id, method, &params);
        assert_eq!(refused["error"]["code"], -32002, "{method}: {refused}");
    }
}

#[test]
fn a_session_starts_with_the_options_the_client_chose() {
    let mut harness = Harness::start(vec![Script::text("fine")], PermissionMode::Ask);
    harness.initialize(1);
    let cwd = harness.root.path().join("workspace");
    let client = harness.client();
    let current = |answer: &Value| -> Vec<Value> {
        let options = answer["result"]["configOptions"].as_array();
        let options = options.unwrap_or_else(|| panic!("no options: {answer}"));
        options
            .iter()
            .map(|option| option["currentValue"].clone())
            .collect()
    };
    // To show before there is a session, which this makes none of.
    let before = client.call(2, "session/options", &json!({"cwd": cwd}));
    assert_eq!(current(&before), ["test/model", "auto", "ask"]);
    let listed = client.call(3, "session/list", &json!({}));
    assert_eq!(listed["result"]["sessions"], json!([]));

    // One that is unknown and one that is not allowed are left out.
    let opened = client.call(
        4,
        "session/new",
        &json!({"cwd": cwd, "mcpServers": [], "configOptions": [
            {"configId": "model", "value": "other/model"},
            {"configId": "effort", "value": "enormous"},
            {"configId": "mode", "value": "plan"},
            {"configId": "colour", "value": "red"},
            {"configId": "fast", "type": "boolean", "value": true},
        ]}),
    );
    assert_eq!(current(&opened), ["other/model", "auto", "plan"]);
    assert_eq!(opened["result"]["modes"]["currentModeId"], "plan");
    // The client does not know the session before the answer.
    assert!(client.updates("current_mode_update").is_empty());

    let session = opened["result"]["sessionId"]
        .as_str()
        .expect("id")
        .to_owned();
    client.call(5, "session/close", &json!({"sessionId": session}));
    let named = json!({"cwd": cwd, "sessionId": session});
    let saved = client.call(6, "session/options", &named);
    assert_eq!(current(&saved), ["other/model", "auto", "plan"]);
    let mut resumed = named.clone();
    resumed["mcpServers"] = json!([]);
    resumed["configOptions"] = json!([{"configId": "effort", "value": "high"}]);
    let resumed = client.call(7, "session/resume", &resumed);
    assert_eq!(current(&resumed), ["other/model", "high", "plan"]);

    let twice =
        json!([{"configId": "mode", "value": "ask"}, {"configId": "mode", "value": "auto"}]);
    for (id, options) in [
        (8, json!("model")),
        (9, json!([{"value": "x"}])),
        (10, json!([{"configId": "mode", "value": true}])),
        (11, twice),
    ] {
        let params = json!({"cwd": cwd, "mcpServers": [], "configOptions": options});
        let refused = client.call(id, "session/new", &params);
        assert_eq!(refused["error"]["code"], -32602, "{refused}");
    }
}

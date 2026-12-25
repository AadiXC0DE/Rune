//! Automatic context compaction through the real CLI, including tool steps.

#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::io::{BufRead as _, Read as _, Write as _};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

#[test]
fn fixture_turns_compact_before_the_next_cli_model_request() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("fixture listener");
    listener.set_nonblocking(true).expect("nonblocking");
    let address = listener.local_addr().expect("address");
    let server = std::thread::spawn(move || {
        let mut requests = Vec::new();
        let mut normal_count = 0;
        let deadline = Instant::now() + Duration::from_secs(30);
        while normal_count < 7 {
            let mut stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "missing CLI request: {requests:?}"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(error) => panic!("accept: {error}"),
            };
            // `accept` inherits `O_NONBLOCK` from a nonblocking listener on
            // macOS, unlike Linux; the read timeout below is the real bound, so
            // the accepted socket must be blocking before it is read.
            stream
                .set_nonblocking(false)
                .expect("blocking request socket");
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .expect("read timeout");
            stream
                .set_write_timeout(Some(Duration::from_secs(10)))
                .expect("write timeout");
            let mut reader = std::io::BufReader::new(&mut stream);
            let mut first = String::new();
            reader.read_line(&mut first).expect("request line");
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).expect("header") > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().expect("length");
                }
            }
            let mut bytes = vec![0; length];
            reader.read_exact(&mut bytes).expect("body");
            drop(reader);
            if first.starts_with("GET ") {
                let body = r#"{"data":[{"id":"fixture-model","context_window":40000}]}"#;
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).expect("catalog response");
                continue;
            }
            let request: Value = serde_json::from_slice(&bytes).expect("request JSON");
            // The instruction is the system text of a standalone summary
            // request, or the last user message of one that shares the prefix.
            let messages = request["messages"].as_array().expect("messages");
            let summary = [messages.first(), messages.last()]
                .into_iter()
                .flatten()
                .filter_map(|message| {
                    message["content"]
                        .as_str()
                        .or_else(|| message["content"][0]["text"].as_str())
                })
                .any(|text| {
                    text.starts_with(rune_agent::compaction::CHECKPOINT_OPENING)
                        || text.starts_with(rune_agent::compaction::CHECKPOINT_UPDATE_OPENING)
                });
            requests.push((summary, request));
            let (delta, finish) = if summary {
                (
                    json!({"content": "## Goal\n- finish the fixture task\n## Constraints\n- none\n## Decisions\n- none\n## State\n### Done\n- the fixture exchanges established the task\n### In progress\n- none\n### Blocked\n- none\n## Next steps\n- continue using the recent conversation and tool results\n## Files that matter\n- fixture.txt\n## Facts to keep\n- none"}),
                    "stop",
                )
            } else {
                normal_count += 1;
                if normal_count == 3 {
                    (
                        json!({"tool_calls": [{"index": 0, "id": "fixture_call", "type": "function", "function": {
                            "name": "read_file", "arguments": "{\"path\":\"fixture.txt\"}"
                        }}]}),
                        "tool_calls",
                    )
                } else {
                    (
                        json!({"content": format!("fixture answer {normal_count}: {}", "x".repeat(30_000))}),
                        "stop",
                    )
                }
            };
            let body = format!(
                "data: {}\n\ndata: [DONE]\n\n",
                json!({"choices": [{"delta": delta, "finish_reason": finish}]})
            );
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).expect("completion response");
        }
        requests
    });
    let dir = tempfile::tempdir().expect("isolated workspace");
    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            r#"
provider = "chat_completions"
base_url = "http://{address}/v1"
api_key_env = "RUNE_COMPACTION_TEST_KEY"
[models.chat_completions]
id = "fixture-model"
context_window = 40000
[limits]
compaction_trigger_percent = 50
compaction_keep_tokens = 0
max_tool_result_bytes = 32768
provider_request_timeout_ms = 5000
"#
        ),
    )
    .expect("config");
    std::fs::write(
        dir.path().join("fixture.txt"),
        ("tool fixture ".repeat(12) + "\n").repeat(180),
    )
    .expect("tool fixture");
    let mut child = Command::new(env!("CARGO_BIN_EXE_rune"))
        .isolated_env()
        .env("HOME", dir.path())
        .env("RUNE_HOME", dir.path().join("state"))
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("XDG_DATA_HOME", dir.path().join("data"))
        .env("RUNE_CONFIG", &config)
        .env("RUNE_COMPACTION_TEST_KEY", "fixture-key")
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("CLI");
    let mut input = child.stdin.take().expect("stdin");
    for turn in 1..=6 {
        let marker = if turn == 1 {
            " REMOVED_SYMBOL_CAFÉ[x].*"
        } else {
            ""
        };
        writeln!(input, "fixture question {turn}{marker}").expect("prompt");
    }
    writeln!(input, "/quit").expect("quit");
    drop(input);
    let output = child.wait_with_output().expect("CLI output");
    let requests = server.join().expect("fixture server");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("stdout");
    assert!(
        stdout.contains("are now a summary for the model"),
        "no CLI compaction event; requests: {:?}; stdout tail: {}",
        requests
            .iter()
            .map(|(summary, body)| (*summary, body.to_string().len()))
            .collect::<Vec<_>>(),
        &stdout[stdout.len().saturating_sub(500)..]
    );
    let first_summary = requests
        .iter()
        .position(|(summary, _)| *summary)
        .expect("automatic summary request");
    let tool_step = requests
        .iter()
        .enumerate()
        .filter(|(_, (summary, _))| !summary)
        .nth(2)
        .expect("tool step")
        .0;
    assert!(
        requests[tool_step + 1].0,
        "the tool result must trigger compaction before its continuation request: {:?}; tool: {}",
        requests
            .iter()
            .map(|(summary, body)| (*summary, body.to_string().len()))
            .collect::<Vec<_>>(),
        requests[tool_step + 1].1["messages"]
            .as_array()
            .expect("messages")
            .last()
            .expect("last")["role"]
    );
    assert!(
        first_summary > 0,
        "a short initial request must not compact"
    );
    let mut compactions = 0;
    for pair in requests.windows(2) {
        if pair[0].0 {
            compactions += 1;
            assert!(!pair[1].0, "the next request should resume the task");
            assert!(pair[1].1.to_string().contains("<conversation-checkpoint>"));
            let bytes = serde_json::to_vec(&pair[1].1).expect("body").len() as u64;
            assert!(
                rune_agent::tokens::estimate_tokens(bytes) < 20_000,
                "compacted request still crosses the configured 50 percent trigger"
            );
        }
    }
    assert_eq!(
        stdout.matches("are now a summary for the model").count(),
        compactions
    );
    assert_eq!(requests.iter().filter(|(summary, _)| !summary).count(), 7);
    assert!(
        requests.iter().any(|(_, request)| request["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .any(|message| message["role"] == "tool")),
        "the tool continuation reached the provider"
    );

    // The removed prompt leaves the live context as a message; the summary
    // carries the user's words alone.
    let last = &requests.last().expect("last request").1;
    let holding: Vec<String> = last["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .map(Value::to_string)
        .filter(|message| message.contains("REMOVED_SYMBOL"))
        .collect();
    assert_eq!(holding.len(), 1, "{holding:?}");
    assert!(
        holding[0].contains("<conversation-checkpoint>"),
        "{}",
        holding[0]
    );
    assert!(
        holding[0].contains(
            r"<user-messages>\n<message>\nfixture question 1 REMOVED_SYMBOL_CAFÉ[x].*\n</message>"
        ),
        "{}",
        holding[0]
    );
    let search = Command::new(env!("CARGO_BIN_EXE_rune"))
        .isolated_env()
        .env("HOME", dir.path())
        .env("RUNE_HOME", dir.path().join("state"))
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("XDG_DATA_HOME", dir.path().join("data"))
        .current_dir(dir.path())
        .args([
            "session",
            "last",
            "--search",
            "removed_symbol_café[x].*",
            "--json",
        ])
        .output()
        .expect("search compacted records");
    assert!(search.status.success(), "{search:?}");
    assert!(search.stderr.is_empty(), "{search:?}");
    let found: Value = serde_json::from_slice(&search.stdout).expect("search JSON");
    let matches = found["matches"].as_array().expect("matching records");
    assert_eq!(matches.len(), 1);
    assert_eq!(
        matches[0]["event"]["text"],
        "fixture question 1 REMOVED_SYMBOL_CAFÉ[x].*"
    );
    let session_id = found["session_id"].as_str().expect("session id");
    let log = std::fs::read_to_string(
        dir.path()
            .join("state/sessions")
            .join(session_id)
            .join("events.jsonl"),
    )
    .expect("original log");
    let original: Value = log
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("frame"))
        .find(|frame| frame["event"]["text"] == matches[0]["event"]["text"])
        .expect("original record");
    assert_eq!(
        matches[0], original,
        "search must preserve the original record and position"
    );
}

/// Nothing states this model's window: no setting, no catalog, no listing.
#[test]
fn a_model_whose_window_is_unknown_is_compacted_at_the_documented_default() {
    use rune_testkit::scripted::{ScriptedProvider, Turn};
    const FILES: usize = 30;
    const DEFAULT_WINDOW: u64 = 128_000;

    let root = tempfile::tempdir().expect("temporary directory");
    let workspace = root.path().join("project");
    std::fs::create_dir(&workspace).expect("workspace");
    let mut turns = Vec::new();
    for index in 0..FILES {
        let line = format!("file {index} holds this line of text, one of many\n");
        let text = line.repeat(30_000 / line.len());
        std::fs::write(workspace.join(format!("{index}.txt")), text).expect("file");
        let arguments = json!({"path": format!("{index}.txt")}).to_string();
        turns.push(Turn::call(&format!("c{index}"), "read_file", &arguments));
    }
    turns.push(Turn::text("all read"));
    for _ in 0..4 {
        turns.push(Turn {
            match_text: Some("Write a checkpoint of the conversation above".to_owned()),
            ..Turn::text(
                "## Goal\n- read the files\n## State\n### Done\n- the first files\n\
                 ## Next steps\n- read the rest\n",
            )
        });
    }
    let provider = ScriptedProvider::start(turns);
    let output = Command::new(env!("CARGO_BIN_EXE_rune"))
        .isolated_env()
        .env("HOME", root.path())
        .env("RUNE_HOME", root.path().join("state"))
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("RUNE_PROVIDER", "chat_completions")
        .env("RUNE_BASE_URL", provider.base_url())
        .env("RUNE_MODEL", "a-model-nobody-describes")
        .env("RUNE_API_KEY_ENV", "RUNE_WINDOW_TEST_KEY")
        .env("RUNE_WINDOW_TEST_KEY", "fixture-key")
        .current_dir(&workspace)
        .args(["ask", "--json", "read every file"])
        .output()
        .expect("headless run");
    assert!(output.status.success(), "{output:?}");
    let largest = provider
        .requests()
        .iter()
        .map(|request| request.prompt_tokens)
        .max()
        .expect("a request");
    assert!(largest < DEFAULT_WINDOW, "{largest} tokens were sent");
    let report: Value = serde_json::from_slice(&output.stdout).expect("report");
    assert_eq!(report["final_output"], "all read");
}

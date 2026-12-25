//! What single vendors send and want back where they leave the common dialect,
//! each in the words of its documentation and through the whole program.
#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod support;
use support::CommandExt as _;

use std::process::Command;

use rune_testkit::routes::{Asked, Reply, RouteServer};
use serde_json::{Value, json};

/// A home of its own, with one file to read in its folder.
struct Home(tempfile::TempDir);

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("home");
        let work = dir.path().join("work");
        std::fs::create_dir(&work).expect("workspace");
        std::fs::write(work.join("main.py"), "x = 1\n").expect("file");
        std::fs::write(dir.path().join("config.toml"), "").expect("settings");
        Self(dir)
    }

    /// The result of one question to `model` of `provider` at the server.
    fn ask(&self, server: &RouteServer, provider: &str, model: &str, more: &[&str]) -> Value {
        let root = self.0.path();
        let output = Command::new(env!("CARGO_BIN_EXE_rune"))
            .isolated_env()
            .env("HOME", root)
            .env("RUNE_HOME", root.join("state"))
            .env("RUNE_CONFIG", root.join("config.toml"))
            .env("RUNE_PROVIDER", provider)
            .env("RUNE_BASE_URL", format!("{}/v1", server.address()))
            .env("RUNE_MODEL", model)
            .env("RUNE_API_KEY_ENV", "VENDOR_TEST_KEY")
            .env("VENDOR_TEST_KEY", "fixture-key")
            // No price list, and none to be fetched.
            .env("RUNE_MODELS_DEV_URL", "http://127.0.0.1:9/none")
            .current_dir(root.join("work"))
            .args(["--permission-mode", "full-access", "ask", "--json"])
            .args(more)
            .arg("Look at main.py.")
            .output()
            .expect("rune runs");
        serde_json::from_slice(&output.stdout).unwrap_or_else(|err| panic!("{err}: {output:?}"))
    }
}

/// The bodies of the requests that asked for an answer.
fn posts(server: &RouteServer) -> Vec<Value> {
    server
        .asked()
        .iter()
        .filter(|asked| asked.method == "POST")
        .map(|asked| serde_json::from_str(&asked.body).expect("a JSON request"))
        .collect()
}

/// A Chat Completions stream of these deltas, ended for `reason`.
fn chat(deltas: &[Value], reason: &str, usage: &Value) -> Reply {
    let mut events: Vec<Value> = deltas
        .iter()
        .map(|delta| json!({"choices":[{"index":0,"delta":delta,"finish_reason":null}]}))
        .collect();
    events.push(json!({"choices":[{"index":0,"delta":{},"finish_reason":reason}],"usage":usage}));
    Reply::events(&events)
}

/// A call of `read_file` on the one file there is.
fn reads() -> Value {
    json!({"tool_calls":[{"index":0,"id":"D681PevKs","type":"function",
        "function":{"name":"read_file","arguments":"{\"path\":\"main.py\"}"}}]})
}

fn called(asked: &Asked) -> bool {
    asked.body.contains(r#""role":"tool""#)
}

#[test]
fn an_answer_that_begins_inside_a_list_of_parts_is_read_whole() {
    let thinks = |text: &str| json!({"type":"thinking","thinking":[{"type":"text","text":text}]});
    let server = RouteServer::start(move |asked| {
        let usage = json!({"prompt_tokens":1000,"completion_tokens":20,"total_tokens":1020});
        if asked.method == "GET" {
            return Reply::missing();
        }
        if called(asked) {
            // An answer of one word fits in the piece that closes the thinking.
            return chat(
                &[
                    json!({"role":"assistant","content":""}),
                    json!({"content":[thinks("One line.")]}),
                    json!({"content":[thinks(""),{"type":"text","text":"Yes."}]}),
                ],
                "stop",
                &usage,
            );
        }
        chat(
            &[
                json!({"role":"assistant","content":""}),
                json!({"content":[thinks("The user wants ")]}),
                json!({"content":[thinks("the file."),{"type":"text","text":"I will"}]}),
                json!({"content":" read it."}),
                reads(),
            ],
            "tool_calls",
            &usage,
        )
    });
    let result = Home::new().ask(&server, "mistral", "mistral-large-latest", &[]);
    assert_eq!(result["output"], "Yes.", "{result}");

    // The whole message goes back, thinking first, as the vendor asks.
    let sent = posts(&server);
    assert_eq!(sent.len(), 2, "one request for each answer");
    let assistant = sent[1]["messages"]
        .as_array()
        .and_then(|messages| messages.iter().find(|it| it["role"] == "assistant"))
        .expect("the first answer");
    assert_eq!(
        assistant["content"],
        json!([
            thinks("The user wants the file."),
            {"type":"text","text":"I will read it."}
        ])
    );
}

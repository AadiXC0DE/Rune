//! `rune ask` against the model servers people run themselves: each fake
//! answers at the addresses that server documents.
#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod support;
use support::CommandExt as _;

use std::process::{Command, Output};

use rune_testkit::routes::{Asked, Reply, RouteServer};
use serde_json::{Value, json};

struct Home(tempfile::TempDir);

impl Home {
    /// A private profile using `provider` at the server, plus `more` settings.
    fn new(server: &RouteServer, provider: &str, more: &str) -> Self {
        let dir = tempfile::tempdir().expect("profile");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                .expect("private profile");
        }
        let config = format!(
            "provider = '{provider}'\nanonymous = true\nbase_url = '{}/v1'\npermission_mode = 'full-access'\n{more}\n",
            server.address()
        );
        rune_core::paths::write_private(
            camino::Utf8Path::from_path(&dir.path().join("config.toml")).expect("UTF-8"),
            &config,
        )
        .expect("config");
        Self(dir)
    }

    fn run(&self, args: &[&str]) -> Output {
        let dir = self.0.path();
        let work = dir.join("work");
        std::fs::create_dir_all(&work).expect("workspace");
        Command::new(env!("CARGO_BIN_EXE_rune"))
            .isolated_env()
            .env("HOME", dir)
            .env("RUNE_HOME", dir.join("state"))
            .env("RUNE_CONFIG", dir.join("config.toml"))
            .current_dir(work)
            .args(args)
            .output()
            .expect("rune runs")
    }

    /// Runs one `ask` and returns its result and what it said on the side.
    fn ask(&self, args: &[&str]) -> (Value, String) {
        let output = self.run(&[&["ask", "--json"], args].concat());
        let said = String::from_utf8_lossy(&output.stderr).into_owned();
        let result = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|err| panic!("{err}: {output:?}"));
        (result, said)
    }
}

fn usage() -> Value {
    json!({"prompt_tokens": 100, "completion_tokens": 5})
}

fn chats(server: &RouteServer) -> Vec<Asked> {
    server
        .asked()
        .into_iter()
        .filter(|asked| asked.path == "/v1/chat/completions")
        .collect()
}

/// An Ollama that loads every model with `window` tokens.
fn ollama(window: u64) -> RouteServer {
    RouteServer::start(move |asked| match asked.path.as_str() {
        "/v1/models" => Reply::json(&json!({"data":[{"id":"qwen3:8b","owned_by":"library"}]})),
        "/api/chat" => Reply::json(&json!({"done": true, "done_reason": "load"})),
        "/api/ps" => Reply::json(&json!({"models":[{"name":"qwen3:8b","context_length":window}]})),
        "/api/show" => Reply::json(&json!({
            "model_info": {"general.architecture": "qwen3", "qwen3.context_length": 131_072}
        })),
        "/v1/chat/completions" => Reply::chat(&["Hello."], &usage()),
        _ => Reply::missing(),
    })
}

const OLLAMA_MODEL: &str = "[models]\nollama = 'qwen3:8b'";

#[test]
fn a_request_that_ollama_would_cut_is_never_sent() {
    let server = ollama(4096);
    let home = Home::new(&server, "ollama", OLLAMA_MODEL);
    let long = "count these words ".repeat(1500);
    let (result, said) = home.ask(&[&long]);
    assert_eq!(result["error_code"], "too_large", "{result}");
    let error = result["error"].as_str().unwrap_or_default().to_owned() + &said;
    assert!(error.contains("4096-token window Ollama"), "{error}");
    assert!(error.contains("OLLAMA_CONTEXT_LENGTH"), "{error}");
    assert!(chats(&server).is_empty(), "{:?}", server.lines());
}

#[test]
fn ollama_is_asked_once_and_the_user_hears_of_a_short_window() {
    let server = ollama(16_384);
    let home = Home::new(&server, "ollama", OLLAMA_MODEL);
    let (result, said) = home.ask(&["say hello"]);
    assert_eq!(result["final_output"], "Hello.", "{result}");
    assert!(said.contains("16384 tokens"), "{said}");
    assert_eq!(
        server.lines(),
        ["POST /api/chat", "GET /api/ps", "POST /v1/chat/completions"]
    );
}

#[test]
fn a_configured_window_does_not_hide_what_ollama_loaded() {
    let server = ollama(8192);
    let home = Home::new(
        &server,
        "ollama",
        "[models.ollama]\nid = 'qwen3:8b'\ncontext_window = 64000",
    );
    let long = "count these words ".repeat(1700);
    let (result, said) = home.ask(&[&long]);
    assert_eq!(result["error_code"], "too_large", "{result}");
    assert!(said.contains("so 8192 is used"), "{said}");
    assert!(chats(&server).is_empty());
}

#[test]
fn an_ollama_connected_by_its_address_is_recognised() {
    let server = ollama(4096);
    let home = Home::new(
        &server,
        "chat_completions",
        "[models]\nchat_completions = 'qwen3:8b'",
    );
    let long = "count these words ".repeat(1500);
    let (result, _) = home.ask(&[&long]);
    assert_eq!(result["error_code"], "too_large", "{result}");
    assert!(chats(&server).is_empty(), "{:?}", server.lines());
}

/// How a fake server answers.
type Answer = fn(&Asked) -> Reply;

/// A turn that reads `big.txt` again and again: `reads` calls, then an answer.
fn reads(asked: &Asked, reads: usize) -> Reply {
    let body = asked.json();
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    if asked.body.contains("Write a checkpoint") {
        let summary = "## Goal\n- read the file\n## Constraints\n- none\n## Decisions\n- none\n## State\n### Done\n- read parts\n### In progress\n- none\n### Blocked\n- none\n## Next steps\n- answer\n## Files that matter\n- big.txt\n## Facts to keep\n- none";
        return Reply::chat(&[summary], &usage());
    }
    let done = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .count();
    let compacted = asked.body.contains("conversation-checkpoint");
    if done >= reads || compacted {
        return Reply::chat(&["All read."], &usage());
    }
    Reply::events(&[
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{
            "index":0,"id":format!("c{done}"),"type":"function",
            "function":{"name":"read_file","arguments":format!("{{\"path\":\"big.txt\",\"offset\":{}}}", done.saturating_add(1))}
        }]}}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        json!({"choices":[],"usage":{}}),
    ])
}

#[test]
fn each_server_s_own_answer_bounds_what_ask_sends() {
    const WINDOW: u64 = 32_000;
    let servers: [(&str, &str, Answer); 4] = [
        ("vllm", "chat_completions", |asked| {
            match asked.path.as_str() {
                "/v1/models" => Reply::json(
                    &json!({"data":[{"id":"m","owned_by":"vllm","max_model_len":WINDOW}]}),
                ),
                "/v1/chat/completions" => reads(asked, 40),
                _ => Reply::missing(),
            }
        }),
        ("llama.cpp", "llamacpp", |asked| match asked.path.as_str() {
            "/props?model=m&autoload=false" => Reply::json(
                &json!({"default_generation_settings":{"n_ctx":WINDOW},"total_slots":4}),
            ),
            "/v1/chat/completions" => reads(asked, 40),
            _ => Reply::missing(),
        }),
        ("LM Studio", "lmstudio", |asked| match asked.path.as_str() {
            "/api/v1/models" => {
                Reply::json(&json!({"models":[{"key":"m","max_context_length":262_144,
                "loaded_instances":[{"id":"m","config":{"context_length":WINDOW}}]}]}))
            }
            "/v1/chat/completions" => reads(asked, 40),
            _ => Reply::missing(),
        }),
        ("Ollama", "ollama", |asked| match asked.path.as_str() {
            "/api/chat" => Reply::json(&json!({"done": true})),
            "/api/ps" => {
                Reply::json(&json!({"models":[{"name":"m:latest","context_length":WINDOW}]}))
            }
            "/v1/chat/completions" => reads(asked, 40),
            _ => Reply::missing(),
        }),
    ];
    for (name, provider, answer) in servers {
        let server = RouteServer::start(answer);
        let home = Home::new(&server, provider, &format!("[models]\n{provider} = 'm'"));
        std::fs::create_dir_all(home.0.path().join("work")).expect("workspace");
        let lines: Vec<String> = (0..20_000)
            .map(|n| format!("line {n} of the file"))
            .collect();
        std::fs::write(home.0.path().join("work/big.txt"), lines.join("\n")).expect("file");
        let (result, said) = home.ask(&["read big.txt in parts"]);
        assert_eq!(
            result["final_output"], "All read.",
            "{name}: {result} {said}"
        );
        let sent: Vec<usize> = chats(&server)
            .iter()
            .map(|asked| asked.body.len() / 4)
            .collect();
        assert!(
            sent.iter().all(|tokens| *tokens < 32_000),
            "{name} was sent more than it loaded: {sent:?}"
        );
        assert!(
            sent.iter().any(|tokens| *tokens > 16_000),
            "{name}: the conversation never grew: {sent:?}"
        );
    }
}

#[test]
fn a_configured_window_stands_where_the_server_would_refuse_a_long_prompt() {
    let server = RouteServer::start(|asked| match asked.path.as_str() {
        "/v1/models" => Reply::json(&json!({"data":[{"id":"m","max_model_len":4096}]})),
        "/v1/chat/completions" => Reply::chat(&["Hello."], &usage()),
        _ => Reply::missing(),
    });
    let home = Home::new(
        &server,
        "chat_completions",
        "[models.chat_completions]\nid = 'm'\ncontext_window = 64000",
    );
    let long = "count these words ".repeat(1500);
    let (result, said) = home.ask(&[&long]);
    assert_eq!(result["final_output"], "Hello.", "{result} {said}");
}

#[test]
fn thinking_in_tags_is_not_part_of_the_answer() {
    let server = RouteServer::start(|asked| match asked.path.as_str() {
        "/v1/models" => Reply::json(&json!({"data":[{"id":"m","max_model_len":64_000}]})),
        "/v1/chat/completions" => Reply::chat(
            &[
                "<thi",
                "nk>\nThe user wants a colour.\n</",
                "think>\n\n",
                "Blue.",
            ],
            &usage(),
        ),
        _ => Reply::missing(),
    });
    let home = Home::new(
        &server,
        "chat_completions",
        "[models]\nchat_completions = 'm'",
    );
    let (result, _) = home.ask(&["name a colour"]);
    assert_eq!(result["final_output"], "Blue.", "{result}");
    assert_eq!(result["output"], "Blue.", "{result}");
}

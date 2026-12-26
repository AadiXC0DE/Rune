//! `rune ask` against the model servers people run themselves: each fake
//! answers at the addresses that server documents.
#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod support;
use support::CommandExt as _;

use std::process::{Command, Output};

use rune_testkit::routes::{Asked, Reply, RouteServer};
use serde_json::{Value, json};

/// A folder nobody else can read, as Rune asks of one with its settings.
fn private_folder() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("profile");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
            .expect("private profile");
    }
    dir
}

struct Home(tempfile::TempDir);

impl Home {
    /// A private profile using `provider` at the server, plus `more` settings.
    fn new(server: &RouteServer, provider: &str, more: &str) -> Self {
        let dir = private_folder();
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
        "/api/tags" => Reply::json(&json!({"models":[{"name":"qwen3:8b","model":"qwen3:8b"}]})),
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

/// The variable Ollama itself reads says where it serves, also for whoever wants
/// to talk to it.
#[test]
fn ollama_is_found_where_its_own_variable_says() {
    let server = ollama(32_768);
    let port = server
        .address()
        .rsplit(':')
        .next()
        .expect("port")
        .to_owned();
    let dir = private_folder();
    let work = dir.path().join("work");
    std::fs::create_dir(&work).expect("workspace");
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_rune"))
            .isolated_env()
            .env("HOME", dir.path())
            .env("RUNE_HOME", dir.path().join("state"))
            .env("RUNE_CONFIG", dir.path().join("config.toml"))
            // As its documentation says to have it serve the whole network.
            .env("OLLAMA_HOST", format!("0.0.0.0:{port}"))
            .current_dir(&work)
            .args(args)
            .output()
            .expect("rune runs")
    };
    let connected = run(&["connect", "ollama"]);
    assert!(connected.status.success(), "{connected:?}");
    let output = run(&["ask", "--json", "--model", "qwen3:8b", "say hello"]);
    let result: Value = serde_json::from_slice(&output.stdout).expect("a result");
    assert_eq!(result["final_output"], "Hello.", "{result}");
    // Without a word to `connect` as well.
    let output = run(&[
        "ask",
        "--json",
        "--provider",
        "ollama",
        "--model",
        "qwen3:8b",
        "hi",
    ]);
    let result: Value = serde_json::from_slice(&output.stdout).expect("a result");
    assert_eq!(result["final_output"], "Hello.", "{result}");
}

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
    // What helps is said once.
    assert_eq!(said.matches("OLLAMA_CONTEXT_LENGTH").count(), 1, "{said}");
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
    assert_eq!(result["final_output"], "Hello.", "{result}");
    assert!(said.contains("so 8192 is used"), "{said}");
    // It would have been cut by the server without a word.
    assert!(said.contains("too many for what is left"), "{said}");
    let sent = chats(&server);
    assert!(sent[0].body.contains("characters left out"), "{sent:?}");
    assert!(sent[0].body.len() < long.len(), "{sent:?}");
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
            sent.iter().any(|tokens| *tokens > 12_000),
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

/// A call of the shell tool as open models write it, which leaves a mark.
const CALL: &str = r#"<tool_call>{"name": "shell", "arguments": {"action": "run", "command": "echo ran > mark.txt"}}</tool_call>"#;

/// What a run made of a model that first says `answer`, and `asked` when it is
/// asked whether it meant the call in it.
struct Told {
    said: String,
    requests: usize,
    asked: bool,
    ran: bool,
}

fn tell(provider: &str, prompt: &str, answer: &str, asked: &str) -> Told {
    let (answer, asked) = (answer.to_owned(), asked.to_owned());
    let server = RouteServer::start(move |request| {
        let said = if request.body.contains("function_call_output")
            || request.body.contains("\"role\":\"tool\"")
        {
            "Done."
        } else if request.body.contains("and it was not run") {
            &asked
        } else {
            &answer
        };
        match request.path.as_str() {
            "/v1/chat/completions" => Reply::chat(&[said], &usage()),
            "/v1/responses" => Reply::events(&[
                json!({"type": "response.output_text.delta", "delta": said}),
                json!({"type": "response.completed",
                    "response": {"status": "completed", "output": [], "usage": {}}}),
            ]),
            _ => Reply::missing(),
        }
    });
    let models =
        format!("[models]\n{provider} = 'm'\n[models.m]\nid = 'm'\ncontext_window = 200000");
    let home = Home::new(&server, provider, &models);
    let (result, said) = home.ask(&["--allow-unsandboxed", prompt]);
    let answers = |asked: &Asked| asked.method == "POST" && asked.path.starts_with("/v1/");
    Told {
        said: result["final_output"]
            .as_str()
            .unwrap_or_else(|| panic!("{result} {said}"))
            .to_owned(),
        requests: server.asked().iter().filter(|asked| answers(asked)).count(),
        asked: chats(&server)
            .iter()
            .any(|asked| asked.body.contains("and it was not run")),
        ran: home.0.path().join("work/mark.txt").exists(),
    }
}

#[test]
fn a_tool_call_the_model_only_shows_is_never_run() {
    let shown = [
        format!("The README quotes this:\n```\n{CALL}\n```\nIt is only an example."),
        format!("The README ends with this:\n\n```text\n{CALL}\n```"),
        format!("It looks like this:\n\n{CALL}\n\nThe parser looks for the tag."),
        format!("Models write `{CALL}`"),
    ];
    for provider in ["chat_completions", "ollama", "openai"] {
        for text in &shown {
            let told = tell(provider, "what does the README say?", text, "");
            assert!(!told.ran, "{provider}: {text}");
            assert_eq!(&told.said, text, "{provider}");
            assert_eq!(told.requests, 1, "{provider}: {text}");
        }
    }
    // So is one it was given to read.
    let told = tell("ollama", &format!("Say this again: {CALL}"), CALL, "");
    assert!(!told.ran);
    assert_eq!((told.said.as_str(), told.requests), (CALL, 1));
}

#[test]
fn a_tool_call_that_could_be_an_example_is_asked_about() {
    let shown = format!("A call has this form:\n\n{CALL}");
    let told = tell("ollama", "how do calls look?", &shown, "It was an example.");
    assert!(!told.ran);
    assert_eq!(told.said, format!("{shown}\n\nIt was an example."));
    assert!(told.asked);
    assert_eq!(told.requests, 2);

    let meant = format!("I leave a mark:\n\n{CALL}");
    let told = tell("ollama", "leave a mark", &meant, CALL);
    assert!(told.ran);
    assert!(told.asked);
    assert_eq!(told.said, "Done.");
}

#[test]
fn a_tool_call_a_local_server_did_not_parse_runs() {
    let told = tell(
        "ollama",
        "leave a mark",
        &format!("I leave a mark.\n{CALL}"),
        "",
    );
    assert!(told.ran);
    assert!(!told.asked);
    assert_eq!(told.said, "Done.");
}

#[test]
fn a_picture_is_shown_to_a_model_whose_vendor_says_it_takes_them() {
    let server = RouteServer::start(|asked| match asked.path.as_str() {
        "/v1/chat/completions" if asked.body.contains("\"role\":\"tool\"") => {
            Reply::chat(&["Seen."], &usage())
        }
        "/v1/chat/completions" => Reply::events(&[
            json!({"choices": [{"index": 0, "delta": {"tool_calls": [{
                "index": 0, "id": "c1", "type": "function",
                "function": {"name": "read_file", "arguments": "{\"path\": \"dot.png\"}"},
            }]}}]}),
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
        ]),
        _ => Reply::missing(),
    });
    // No list of models was ever downloaded here.
    let home = Home::new(&server, "chat_completions", "model_catalog = false");
    std::fs::create_dir_all(home.0.path().join("work")).expect("workspace");
    std::fs::write(
        home.0.path().join("work/dot.png"),
        include_bytes!("fixtures/attachment.png"),
    )
    .expect("picture");
    for (model, shown) in [
        ("claude-opus-5-6", true),
        ("gpt-6.3-astra", true),
        ("gemini-3.8-flash", true),
        ("deepseek-flash", true),
        ("deepseek-v4-pro", false),
        ("gpt-oss-120b", false),
        ("some-local-model", false),
    ] {
        let (result, said) = home.ask(&["--model", model, "look at dot.png"]);
        assert_eq!(result["final_output"], "Seen.", "{model}: {result} {said}");
        let last = chats(&server).pop().expect("a request");
        let sent = last.body.contains("data:image/png;base64,");
        assert_eq!(sent, shown, "{model}: {}", last.body);
    }
}

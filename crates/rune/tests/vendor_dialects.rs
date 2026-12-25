//! What single vendors send and want back where they leave the common dialect,
//! each in the words of its documentation and through the whole program.
#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod support;
use support::CommandExt as _;

use std::io::Write as _;
use std::process::{Command, Stdio};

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

    /// `rune` in the folder, with `model` of `provider` at the server.
    fn rune(&self, server: &RouteServer, provider: &str, model: &str) -> Command {
        let root = self.0.path();
        // Gemini's own address has another version in it.
        let version = if provider == "gemini" { "v1beta" } else { "v1" };
        let mut command = Command::new(env!("CARGO_BIN_EXE_rune"));
        command
            .isolated_env()
            .env("HOME", root)
            .env("RUNE_HOME", root.join("state"))
            .env("RUNE_CONFIG", root.join("config.toml"))
            .env("RUNE_PROVIDER", provider)
            .env("RUNE_BASE_URL", format!("{}/{version}", server.address()))
            .env("RUNE_MODEL", model)
            .env("RUNE_API_KEY_ENV", "VENDOR_TEST_KEY")
            .env("VENDOR_TEST_KEY", "fixture-key")
            // No price list, and none to be fetched.
            .env("RUNE_MODELS_DEV_URL", "http://127.0.0.1:9/none")
            .current_dir(root.join("work"))
            .args(["--permission-mode", "full-access"]);
        command
    }

    /// The result of one question.
    fn ask(&self, server: &RouteServer, provider: &str, model: &str, more: &[&str]) -> Value {
        let output = self
            .rune(server, provider, model)
            .args(["ask", "--json"])
            .args(more)
            .arg("Look at main.py.")
            .output()
            .expect("rune runs");
        serde_json::from_slice(&output.stdout).unwrap_or_else(|err| panic!("{err}: {output:?}"))
    }

    /// What a session shows into which `lines` are typed.
    fn session(&self, server: &RouteServer, provider: &str, model: &str, lines: &str) -> String {
        std::fs::write(
            self.0.path().join("config.toml"),
            "effort = \"high\"\nsession_titles = false\n[limits]\ncompaction_keep_tokens = 0\n",
        )
        .expect("settings");
        let mut child = self
            .rune(server, provider, model)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("rune");
        let mut typed = child.stdin.take().expect("input");
        write!(typed, "{lines}\n/quit\n").expect("typed");
        drop(typed);
        let output = child.wait_with_output().expect("output");
        let shown = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(output.status.success(), "{shown}");
        shown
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

#[test]
fn what_grok_thinks_is_part_of_what_a_run_costs() {
    let answers = |usage: Value| {
        RouteServer::start(move |asked| match asked.method.as_str() {
            "GET" => Reply::missing(),
            _ => chat(
                &[json!({"role":"assistant","content":"303."})],
                "stop",
                &usage,
            ),
        })
    };
    // In the shape of the vendor's reference: the total holds the reasoning and
    // `completion_tokens` does not.
    let mut usage = json!({
        "prompt_tokens": 32_000, "completion_tokens": 9, "total_tokens": 126_009,
        "prompt_tokens_details": {"cached_tokens": 6_000},
        "completion_tokens_details": {"reasoning_tokens": 94_000}
    });
    let server = answers(usage.clone());
    let result = Home::new().ask(&server, "xai", "grok-4.7", &[]);
    assert_eq!(result["usage"]["output_tokens"], 94_009, "{result}");
    // 26,000 at $2, 6,000 at $0.50 and 94,009 at $6 per million tokens.
    assert_eq!(result["cost_usd"], "0.619054", "{result}");

    // What it says it charged is the cost, to the ten thousandth of a millionth.
    usage["cost_in_usd_ticks"] = json!(6_210_540_001_u64);
    let server = answers(usage);
    let result = Home::new().ask(&server, "xai", "grok-4.7", &["--max-cost", "0.60"]);
    assert_eq!(result["cost_usd"], "0.621055", "{result}");
}

/// A Responses stream that says `text`, answered in `tier`.
fn responds(text: &str, tier: &str) -> Reply {
    let item = json!({"type":"message","id":"msg_1","role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":text,"annotations":[]}]});
    Reply::events(&[
        json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":0,
            "content_index":0,"delta":text}),
        json!({"type":"response.output_item.done","output_index":0,"item":item}),
        json!({"type":"response.completed","response":{"id":"r","status":"completed",
            "service_tier":tier,"output":[item],"usage":{
                "input_tokens":1000,"output_tokens":100,"total_tokens":1100,
                "input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0}}}}),
    ])
}

#[test]
fn fast_mode_costs_what_the_tier_of_the_answer_costs() {
    let cost = |tier: &'static str, more: &[&str]| {
        let server = RouteServer::start(move |asked| match asked.method.as_str() {
            "GET" => Reply::missing(),
            _ => responds("Done.", tier),
        });
        let result = Home::new().ask(&server, "openai", "gpt-6.1-sol", more);
        let sent = posts(&server);
        assert_eq!(sent[0].get("service_tier").is_some(), !more.is_empty());
        result["cost_usd"].as_str().expect("a price").to_owned()
    };
    // 1,000 in at $2 and 100 out at $10 per million tokens.
    assert_eq!(cost("default", &[]), "0.003000");
    assert_eq!(cost("priority", &["--fast"]), "0.006000");
    // Under load it falls back to the ordinary tier and its price.
    assert_eq!(cost("default", &["--fast"]), "0.003000");
}

#[test]
fn an_answer_the_vendor_broke_off_is_asked_for_again() {
    for (provider, model, reason) in [
        ("zai", "glm-5.3", "network_error"),
        ("deepseek", "deepseek-flash", "insufficient_system_resource"),
        ("deepseek", "deepseek-flash", "aborted"),
    ] {
        let broken = std::sync::atomic::AtomicBool::new(false);
        let server = RouteServer::start(move |asked| {
            let usage = json!({"prompt_tokens":1000,"completion_tokens":10,"total_tokens":1010});
            if asked.method == "GET" {
                return Reply::missing();
            }
            if broken.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return chat(&[json!({"content":"All three steps."})], "stop", &usage);
            }
            chat(&[json!({"content":"The first st"})], reason, &usage)
        });
        let result = Home::new().ask(&server, provider, model, &[]);
        assert_eq!(result["output"], "All three steps.", "{reason}: {result}");
        assert_eq!(posts(&server).len(), 2, "{reason}");
        // What the broken one cost is not forgotten.
        assert_eq!(result["usage"]["input_tokens"], 2_000, "{reason}: {result}");
    }
}

#[test]
fn an_answer_stopped_as_sensitive_is_no_finished_one() {
    let server = RouteServer::start(|asked| match asked.method.as_str() {
        "GET" => Reply::missing(),
        _ => chat(
            &[json!({"content":"The first st"})],
            "sensitive",
            &json!({"prompt_tokens":1000,"completion_tokens":10,"total_tokens":1010}),
        ),
    });
    let result = Home::new().ask(&server, "zai", "glm-5.3", &[]);
    assert_ne!(result["exit_code"], 0, "{result}");
    assert_eq!(result["stop_reason"], "content_filter", "{result}");
}

const SUMMARY: &str = "## Goal\n- answer\n## Constraints\n- none\n## Decisions\n- none\n## State\n### Done\n- two answers\n### In progress\n- none\n### Blocked\n- none\n## Next steps\n- answer\n## Files that matter\n- none\n## Facts to keep\n- none";

/// Answers every dialect in a few words, or with a summary where one is asked for.
fn talks() -> RouteServer {
    RouteServer::start(|asked| {
        if asked.method == "GET" {
            return Reply::missing();
        }
        let text = if asked
            .body
            .contains("Reply with text only and call no tools")
        {
            SUMMARY
        } else {
            "Answered."
        };
        if asked.path.contains("GenerateContent") {
            return Reply::events(&[json!({
                "candidates":[{"content":{"role":"model","parts":[{"text":text}]},"finishReason":"STOP"}],
                "usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":5,"totalTokenCount":15}
            })]);
        }
        if asked.path.ends_with("/responses") {
            return responds(text, "default");
        }
        let usage = json!({"prompt_tokens":10,"completion_tokens":5,"total_tokens":15});
        chat(&[json!({"content":text})], "stop", &usage)
    })
}

/// A request without its conversation and its ceiling: what a provider reads
/// before the conversation, or beside it.
fn settings(body: &Value) -> Value {
    let mut rest = body.clone();
    let fields = rest.as_object_mut().expect("an object");
    for name in ["messages", "input", "contents", "max_tokens"] {
        fields.remove(name);
    }
    if let Some(generation) = fields.get_mut("generationConfig") {
        generation
            .as_object_mut()
            .expect("fields")
            .remove("maxOutputTokens");
    }
    rest
}

/// The conversation of a request, as the text of its messages.
fn conversation(body: &Value) -> Vec<String> {
    ["messages", "input", "contents"]
        .iter()
        .find_map(|name| body[*name].as_array())
        .map(|messages| messages.iter().map(Value::to_string).collect())
        .expect("a conversation")
}

#[test]
fn a_question_on_the_side_and_a_summary_read_the_cache_of_the_conversation() {
    for (provider, model, kept, choice) in [
        // These read the level first, and Gemini the way tools may be called too.
        ("gemini", "gemini-3.8-flash", true, false),
        ("moonshot", "kimi-k3.1-pro", true, true),
        ("openai", "gpt-5.5", true, true),
        // Of these nobody says so, and they think as little as they can.
        ("deepseek", "deepseek-flash", false, true),
        ("xai", "grok-4.7", false, true),
    ] {
        let server = talks();
        let shown = Home::new().session(
            &server,
            provider,
            model,
            "one
/btw what?
two
/compact",
        );
        let sent = posts(&server);
        assert_eq!(sent.len(), 4, "{provider}: {shown}");
        for (before, beside) in [(&sent[0], &sent[1]), (&sent[2], &sent[3])] {
            let (old, new) = (conversation(before), conversation(beside));
            assert_eq!(old[..], new[..old.len()], "{provider}");
            let (mut old, mut new) = (settings(before), settings(beside));
            let chosen = |body: &mut Value| {
                let fields = body.as_object_mut().expect("fields");
                fields.remove("tool_choice")
            };
            assert_eq!(chosen(&mut old) != chosen(&mut new), choice, "{provider}");
            assert_eq!(old == new, kept, "{provider}: {old} {new}");
        }
    }
}

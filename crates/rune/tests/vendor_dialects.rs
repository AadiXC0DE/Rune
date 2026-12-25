//! What single vendors send and want back where they leave the common dialect,
//! each in the words of its documentation and through the whole program.
#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod support;
use support::CommandExt as _;

use std::fmt::Write as _;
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
        self.talk(
            &mut self.rune(server, provider, model),
            "effort = \"high\"\nsession_titles = false\n[limits]\ncompaction_keep_tokens = 0\n",
            lines,
        )
    }

    /// The same for a command that is ready, with settings of its own.
    fn talk(&self, command: &mut Command, settings: &str, lines: &str) -> String {
        std::fs::write(self.0.path().join("config.toml"), settings).expect("settings");
        let mut child = command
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

#[test]
fn a_turn_begun_elsewhere_goes_on_with_gemini() {
    let server = RouteServer::start(|asked| {
        if asked.method == "GET" {
            return Reply::missing();
        }
        if !asked.path.contains("GenerateContent") {
            return if called(asked) {
                Reply::error(402, &json!({"error":{"message":"Insufficient Balance"}}))
            } else {
                chat(
                    &[reads()],
                    "tool_calls",
                    &json!({"prompt_tokens":10,"completion_tokens":5}),
                )
            };
        }
        // The first call of a step may not come without a signature.
        let unsigned = asked.json()["contents"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|content| content["parts"].as_array())
            .filter_map(|parts| parts.iter().find(|part| part.get("functionCall").is_some()))
            .any(|part| part["thoughtSignature"] != "skip_thought_signature_validator");
        if unsigned {
            return Reply::error(
                400,
                &json!({"error":{"code":400,"status":"INVALID_ARGUMENT",
                "message":"Function call `read_file` in the `1.` content block is missing a `thought_signature`."}}),
            );
        }
        Reply::events(&[json!({
            "candidates":[{"content":{"role":"model","parts":[{"text":"One line."}]},"finishReason":"STOP"}],
            "usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":5,"totalTokenCount":15}
        })])
    });
    let home = Home::new();
    let root = home.0.path();
    let at = |version: &str| format!("{}/{version}", server.address());
    let known = json!({"version": 1, "providers": {"gemini": {
        "base_url": at("v1beta"), "anonymous": true, "models": [{"id": "gemini-helium"}],
    }}});
    let state = camino::Utf8PathBuf::from_path_buf(root.join("state")).expect("utf8");
    rune_core::paths::create_dir_private(&state).expect("state");
    rune_core::paths::write_private(&state.join("connections.json"), &known.to_string())
        .expect("connections");
    // No provider in the environment, which would hold for the whole session.
    let settings = format!(
        "provider = \"deepseek\"\nbase_url = \"{}\"\nanonymous = true\nsession_titles = false\n\
         [models]\ndeepseek = \"deepseek-flash\"\n",
        at("v1")
    );
    let mut command = home.rune(&server, "deepseek", "deepseek-flash");
    command.arg("--accessible");
    for name in ["PROVIDER", "BASE_URL", "MODEL", "API_KEY_ENV"] {
        command.env_remove(format!("RUNE_{name}"));
    }
    let shown = home.talk(
        &mut command,
        &settings,
        "Look at main.py.\n/model gemini::gemini-helium\n/retry",
    );
    let (_, after) = shown
        .rsplit_once("Insufficient Balance")
        .expect("a refusal");
    assert!(after.contains("One line."), "{shown}");
}

#[test]
fn what_a_model_thinks_after_it_spoke_stays_behind_what_it_said() {
    let items = [
        json!({"type":"reasoning","id":"rs_a","summary":[],"encrypted_content":"A=="}),
        json!({"type":"message","id":"msg_a","role":"assistant","status":"completed","phase":"commentary",
            "content":[{"type":"output_text","text":"Reading.","annotations":[]}]}),
        json!({"type":"reasoning","id":"rs_b","summary":[],"encrypted_content":"B=="}),
        json!({"type":"function_call","id":"fc_1","status":"completed","call_id":"call_1",
            "name":"read_file","arguments":"{\"path\":\"main.py\"}"}),
    ];
    let came = items.clone();
    let server = RouteServer::start(move |asked| {
        if asked.method == "GET" {
            return Reply::missing();
        }
        if asked.body.contains("function_call_output") {
            return responds("One line.", "default");
        }
        let mut events = Vec::new();
        for (at, item) in came.iter().enumerate() {
            events.push(json!({"type":"response.output_item.added","output_index":at,"item":item}));
            if item["type"] == "message" {
                events.push(
                    json!({"type":"response.output_text.delta","item_id":"msg_a",
                    "output_index":at,"content_index":0,"delta":"Reading."}),
                );
            }
            events.push(json!({"type":"response.output_item.done","output_index":at,"item":item}));
        }
        events.push(
            json!({"type":"response.completed","response":{"id":"r","status":"completed",
            "output":came,"usage":{"input_tokens":10,"output_tokens":5}}}),
        );
        Reply::events(&events)
    });
    let result = Home::new().ask(&server, "openai", "gpt-6.2-sol", &[]);
    assert_eq!(result["output"], "One line.", "{result}");
    let sent = posts(&server);
    let input = sent[1]["input"].as_array().expect("items");
    let from = input
        .iter()
        .position(|item| item["type"] == "reasoning")
        .expect("reasoning");
    // Every item as it came, but for the names of those Rune writes itself.
    let named = |item: &Value| {
        let mut item = item.clone();
        let fields = item.as_object_mut().expect("an item");
        if item_is_rewritten(fields) {
            fields.remove("id");
        }
        if fields["type"] == "function_call" {
            fields.remove("status");
        }
        item
    };
    let sent: Vec<Value> = input[from..from + 4].iter().map(named).collect();
    let came: Vec<Value> = items.iter().map(named).collect();
    assert_eq!(sent, came);
}

fn item_is_rewritten(item: &serde_json::Map<String, Value>) -> bool {
    item["type"] != "reasoning"
}

#[test]
fn a_reviewer_that_has_to_think_has_room_for_its_decision() {
    for (provider, model, reviews) in [
        // They are known to think, so the first review has the room.
        ("moonshot", "kimi-k3.1-pro", 1),
        ("zai", "glm-5.3", 1),
        ("minimax", "MiniMax-M3.1-Flash", 1),
        // Nothing is known of this one, which is found out by asking.
        ("chat_completions", "my-model", 2),
    ] {
        let server = RouteServer::start(|asked| {
            let usage = json!({"prompt_tokens":10,"completion_tokens":5,"total_tokens":15});
            if asked.method == "GET" {
                return Reply::missing();
            }
            if asked.body.contains("You review one action") {
                // It thinks a good thousand tokens before it says anything.
                let ceiling = asked.json()["max_tokens"].as_u64().expect("a ceiling");
                let thought = json!({"reasoning_content":"The user asked for it."});
                return if ceiling < 2_000 {
                    chat(&[thought], "length", &usage)
                } else {
                    chat(&[thought, json!({"content":"clear"})], "stop", &usage)
                };
            }
            if called(asked) {
                return chat(&[json!({"content":"Done."})], "stop", &usage);
            }
            let arguments = r#"{"action":"run","command":"echo x >> ran.txt"}"#;
            let call = json!({"tool_calls":[{"index":0,"id":"D681PevKs","type":"function",
                "function":{"name":"shell","arguments":arguments}}]});
            chat(&[call], "tool_calls", &usage)
        });
        let home = Home::new();
        let ran = home.0.path().join("work/ran.txt");
        // There already: a command that only creates a file needs no review where
        // a sandbox holds it.
        std::fs::write(&ran, "").expect("file");
        let output = home
            .rune(&server, provider, model)
            .with_external_programs()
            .args(["--permission-mode", "auto", "--allow-unsandboxed"])
            .args(["ask", "--json", "Mark the file."])
            .output()
            .expect("rune runs");
        let said = String::from_utf8_lossy(&output.stdout).into_owned();
        let asked = posts(&server);
        let asked = asked
            .iter()
            .filter(|body| body.to_string().contains("You review one action"));
        assert_eq!(asked.count(), reviews, "{provider}: {said}");
        let marked = std::fs::read_to_string(&ran).expect("file");
        assert!(marked.contains('x'), "{provider}: {said}");
    }
}

#[test]
fn a_limit_and_a_full_window_are_told_from_other_errors() {
    // A plan that is used up for the week is not asked again.
    let server = RouteServer::start(|asked| match asked.method.as_str() {
        "GET" => Reply::missing(),
        _ => Reply::error(
            429,
            &json!({"error":{"code":"1310",
                "message":"Weekly/Monthly Limit Exhausted. Your limit will reset at 2026-12-28 10:00:00"}}),
        ),
    });
    let result = Home::new().ask(&server, "zai", "glm-5.3", &[]);
    assert_eq!(posts(&server).len(), 1, "{result}");
    assert_ne!(result["exit_code"], 0, "{result}");

    // A conversation Kimi finds too long is summarized, not given up.
    let server = RouteServer::start(|asked| {
        let usage = json!({"prompt_tokens":10,"completion_tokens":5,"total_tokens":15});
        if asked.method == "GET" {
            return Reply::missing();
        }
        if asked.body.contains("Use exactly these headings") {
            return chat(&[json!({"content":SUMMARY})], "stop", &usage);
        }
        if called(asked) {
            return Reply::error(
                400,
                &json!({"error":{"type":"invalid_request_error","message":"Input token length too long"}}),
            );
        }
        chat(&[reads()], "tool_calls", &usage)
    });
    let result = Home::new().ask(&server, "moonshot", "kimi-k3.1-pro", &[]);
    assert_eq!(result["counters"]["compactions"], 1, "{result}");
}

#[test]
fn a_new_effort_on_gpt_6_leaves_the_cache_as_it_is() {
    let server = talks();
    let home = Home::new();
    let shown = home.talk(
        &mut home.rune(&server, "openai", "gpt-6.1-sol"),
        "effort = \"high\"\nsession_titles = false\n[limits]\ncompaction_keep_tokens = 0\n\
         [providers.openai.compat]\neffort_in_messages = true\n",
        "one\n/effort max\ntwo\n/btw what?\n/compact\nthree",
    );
    assert!(!shown.contains("pays for the whole"), "{shown}");
    let sent = posts(&server);
    assert_eq!(sent.len(), 5, "{shown}");
    // The effort beside the conversation, and those inside with the text behind them.
    let told = |body: &Value| {
        let mut told = body["reasoning"]["effort"].to_string();
        let input = body["input"].as_array().expect("items");
        for pair in input.windows(2) {
            if pair[0]["type"] == "configuration_update" {
                let text = pair[1]["content"][0]["text"].as_str().expect("a message");
                let word = text.split(['>', ' ']).next().unwrap_or_default();
                write!(told, " {}@{word}", pair[0]["reasoning"]["effort"]).expect("text");
            }
        }
        told.replace('"', "")
    };
    let all: Vec<String> = sent.iter().map(told).collect();
    assert_eq!(
        all[..3],
        ["high", "high max@two", "high max@two low@<side_question"]
    );
    // The summary thinks little as well, and what follows it begins afresh.
    assert!(all[3].starts_with("high max@two low@"), "{}", all[3]);
    assert_eq!(all[4], "max");
    for (before, after) in [(0, 1), (1, 2), (1, 3)] {
        let (before, after) = (&sent[before], &sent[after]);
        let (old, new) = (conversation(before), conversation(after));
        assert_eq!(old[..], new[..old.len()]);
        assert_eq!(before["reasoning"], after["reasoning"]);
        assert_eq!(before["tools"], after["tools"]);
    }
}

/// What none of the rules above is about. One field more or less is refused by a
/// strict server, or empties the cache of everybody who goes on after an upgrade.
#[test]
fn the_other_vendors_are_sent_what_they_always_were() {
    let stream = json!({"include_usage": true});
    let call = json!([{"id":"D681PevKs","type":"function",
        "function":{"name":"read_file","arguments":"{\"path\":\"main.py\"}"}}]);
    let common = |more: Value| {
        let mut fields = json!({"stream": true, "stream_options": stream,
            "tool_choice": "auto", "parallel_tool_calls": true});
        for (name, value) in more.as_object().expect("fields") {
            fields[name] = value.clone();
        }
        fields
    };
    let answer = |more: Value| {
        let mut fields = json!({"role": "assistant", "content": null, "tool_calls": call});
        for (name, value) in more.as_object().expect("fields") {
            fields[name] = value.clone();
        }
        fields
    };
    let back = json!({"reasoning_content": "Look."});
    for (provider, model, settings, assistant) in [
        (
            "deepseek",
            "deepseek-flash",
            json!({"thinking": {"type": "enabled"}, "reasoning_effort": "high"}),
            back.clone(),
        ),
        (
            "zai",
            "glm-5.3",
            json!({"thinking": {"type": "enabled", "clear_thinking": false},
                "reasoning_effort": "high", "temperature": 1.0}),
            back.clone(),
        ),
        (
            "minimax",
            "MiniMax-M3.1-Flash",
            json!({"reasoning_split": true, "reasoning_effort": "high",
                "temperature": 1.0, "top_p": 0.95}),
            back,
        ),
        (
            "groq",
            "openai/gpt-oss-120b",
            json!({"reasoning_effort": "high"}),
            json!({}),
        ),
        (
            "chat_completions",
            "my-model",
            json!({"reasoning_effort": "high"}),
            json!({}),
        ),
        (
            "chat_completions",
            "mistral-large-latest",
            json!({}),
            json!({}),
        ),
    ] {
        let server = RouteServer::start(|asked| {
            let usage = json!({"prompt_tokens":10,"completion_tokens":5,"total_tokens":15});
            if asked.method == "GET" {
                return Reply::missing();
            }
            if called(asked) {
                return chat(&[json!({"content":"One line."})], "stop", &usage);
            }
            chat(
                &[json!({"reasoning_content":"Look."}), reads()],
                "tool_calls",
                &usage,
            )
        });
        Home::new().ask(&server, provider, model, &["--effort", "high"]);
        let sent = posts(&server);
        assert_eq!(sent.len(), 2, "{provider}");
        for body in &sent {
            let mut fields = body.clone();
            let held = fields.as_object_mut().expect("fields");
            for name in ["model", "messages", "tools"] {
                held.remove(name).expect(name);
            }
            assert_eq!(fields, common(settings.clone()), "{provider}");
        }
        let messages = sent[1]["messages"].as_array().expect("messages");
        assert_eq!(
            messages[messages.len() - 2],
            answer(assistant),
            "{provider}"
        );
        for message in messages {
            let content = &message["content"];
            assert!(
                content.is_string() || content.is_null(),
                "{provider}: {content}"
            );
        }
    }
}

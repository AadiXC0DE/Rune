//! Every provider family through the two places a new model version breaks
//! first: a conversation that outgrows the window, and one that holds an image.
//!
//! Each fake speaks its family's own dialect and refuses, in the vendor's own
//! words, what that vendor is known to refuse.
#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod support;
use support::CommandExt as _;

use std::process::Command;
use std::sync::Mutex;

use rune_testkit::routes::{Asked, Reply, RouteServer};
use serde_json::{Value, json};

/// How a family is spoken to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Wire {
    Chat,
    Messages,
    Responses,
    Gemini,
}

/// A provider family as its vendor serves it.
#[derive(Clone, Copy)]
struct Family {
    preset: &'static str,
    model: &'static str,
    wire: Wire,
    /// What it answers, with status 400, to a prompt that is too long.
    overflow: &'static str,
    /// Whether it is sent images.
    sees: bool,
    /// Why it would refuse a request that is not too long, if it would.
    refuses: fn(&Value) -> Option<&'static str>,
}

const fn accepts_all(_: &Value) -> Option<&'static str> {
    None
}

/// Sonnet from 5.6 on refuses every way of turning its thinking off.
fn always_thinks(body: &Value) -> Option<&'static str> {
    let kind = body["thinking"]["type"].as_str()?;
    matches!(kind, "between_tools" | "disabled").then_some(
        "\"thinking.type\" is not supported for this model. Use \"thinking.type.adaptive\" and to minimize thinking, set \"output_config.effort\" to \"low\".",
    )
}

/// DeepSeek and Kimi refuse a conversation with tools in which an earlier
/// answer came back without its reasoning.
fn wants_reasoning(body: &Value) -> Option<&'static str> {
    let tools = body["tools"]
        .as_array()
        .is_some_and(|tools| !tools.is_empty());
    let missing = body["messages"].as_array()?.iter().any(|message| {
        message["role"] == "assistant" && message.get("reasoning_content").is_none()
    });
    (tools && missing).then_some("reasoning_content is required in every assistant message")
}

const FAMILIES: &[Family] = &[
    Family {
        preset: "anthropic",
        model: "claude-sonnet-5-6",
        wire: Wire::Messages,
        overflow: r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 1000500 tokens > 1000000 maximum"}}"#,
        sees: true,
        refuses: always_thinks,
    },
    Family {
        preset: "anthropic",
        model: "claude-haiku-5-5",
        wire: Wire::Messages,
        overflow: r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 210000 tokens > 200000 maximum"}}"#,
        sees: true,
        refuses: accepts_all,
    },
    Family {
        preset: "openai",
        model: "gpt-6.1-sol",
        wire: Wire::Responses,
        overflow: r#"{"error":{"message":"Your input exceeds the context window of this model. Please adjust your input and try again.","type":"invalid_request_error","param":"input","code":"context_length_exceeded"}}"#,
        sees: true,
        refuses: accepts_all,
    },
    Family {
        preset: "gemini",
        model: "gemini-3.8-flash",
        wire: Wire::Gemini,
        overflow: r#"{"error":{"code":400,"message":"The input token count (1200000) exceeds the maximum number of tokens allowed (1048576).","status":"INVALID_ARGUMENT"}}"#,
        sees: true,
        refuses: accepts_all,
    },
    Family {
        preset: "deepseek",
        model: "deepseek-flash",
        wire: Wire::Chat,
        overflow: r#"{"error":{"message":"This model's maximum context length is 131072 tokens. However, you requested 140000 tokens.","type":"invalid_request_error","code":"invalid_request_error"}}"#,
        sees: true,
        refuses: wants_reasoning,
    },
    Family {
        preset: "deepseek",
        model: "deepseek-v4-pro",
        wire: Wire::Chat,
        overflow: r#"{"error":{"message":"This model's maximum context length is 131072 tokens. However, you requested 140000 tokens.","type":"invalid_request_error","code":"invalid_request_error"}}"#,
        sees: false,
        refuses: wants_reasoning,
    },
    Family {
        preset: "moonshot",
        model: "kimi-k3.1-pro",
        wire: Wire::Chat,
        overflow: r#"{"error":{"message":"Invalid request: Your request exceeded model token limit: 262144","type":"invalid_request_error"}}"#,
        sees: true,
        refuses: wants_reasoning,
    },
    Family {
        preset: "zai",
        model: "glm-5.3",
        wire: Wire::Chat,
        overflow: r#"{"error":{"code":"1261","message":"Prompt exceeds max length"}}"#,
        sees: true,
        refuses: accepts_all,
    },
    Family {
        preset: "minimax",
        model: "MiniMax-M3.1-Flash",
        wire: Wire::Chat,
        overflow: r#"{"error":{"message":"invalid params, context window exceeds limit (2013)","type":"bad_request_error"}}"#,
        sees: true,
        refuses: accepts_all,
    },
    Family {
        preset: "mistral",
        model: "mistral-large-latest",
        wire: Wire::Chat,
        overflow: r#"{"object":"error","message":"Prompt contains 300000 tokens and 0 draft tokens, too large for model with 262144 maximum context length","type":"invalid_request_error","code":"3051"}"#,
        sees: true,
        refuses: accepts_all,
    },
    Family {
        preset: "openrouter",
        model: "qwen/qwen3-max",
        wire: Wire::Chat,
        overflow: r#"{"error":{"message":"This endpoint's maximum context length is 262144 tokens. However, you requested about 300000 tokens.","code":400}}"#,
        sees: true,
        refuses: accepts_all,
    },
    Family {
        preset: "llamacpp",
        model: "llama-4",
        wire: Wire::Chat,
        overflow: r#"{"error":{"code":400,"message":"the request exceeds the available context size, try increasing it","type":"exceed_context_size_error","n_prompt_tokens":40000,"n_ctx":32768}}"#,
        sees: true,
        refuses: accepts_all,
    },
];

impl Wire {
    /// An answer in text.
    fn text(self, text: &str) -> Reply {
        match self {
            Self::Chat => Reply::chat(&[text], &json!({})),
            Self::Messages => Self::blocks(
                &json!({"type":"text","text":""}),
                &json!({"type":"text_delta","text":text}),
                "end_turn",
            ),
            Self::Responses => Reply::events(&[
                json!({"type":"response.output_text.delta","delta":text}),
                json!({"type":"response.completed","response":{"status":"completed","output":[]}}),
            ]),
            Self::Gemini => Reply::events(&[json!({"candidates":[{"content":{"role":"model",
                "parts":[{"text":text}]},"finishReason":"STOP"}]})]),
        }
    }

    /// A call of `read_file` on the file with this number.
    fn read(self, number: usize) -> Reply {
        let arguments = json!({"path": format!("f{number}.txt")});
        let id = format!("call_{number}");
        match self {
            Self::Chat => Reply::events(&[
                json!({"choices":[{"index":0,"delta":{"reasoning_content":"One more file.","tool_calls":[{
                    "index":0,"id":id,"type":"function",
                    "function":{"name":"read_file","arguments":arguments.to_string()}}]}}]}),
                json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
            ]),
            Self::Messages => Self::blocks(
                &json!({"type":"tool_use","id":id,"name":"read_file","input":{}}),
                &json!({"type":"input_json_delta","partial_json":arguments.to_string()}),
                "tool_use",
            ),
            Self::Responses => Reply::events(&[
                json!({"type":"response.output_item.added","output_index":0,"item":{
                    "id":format!("fc_{number}"),"type":"function_call","call_id":id,"name":"read_file","arguments":""}}),
                json!({"type":"response.function_call_arguments.delta","output_index":0,
                    "item_id":format!("fc_{number}"),"delta":arguments.to_string()}),
                json!({"type":"response.output_item.done","output_index":0,"item":{
                    "id":format!("fc_{number}"),"type":"function_call","call_id":id,"name":"read_file",
                    "arguments":arguments.to_string()}}),
                json!({"type":"response.completed","response":{"status":"completed","output":[]}}),
            ]),
            Self::Gemini => Reply::events(&[json!({"candidates":[{"content":{"role":"model",
                "parts":[{"functionCall":{"name":"read_file","args":arguments}}]},"finishReason":"STOP"}]})]),
        }
    }

    /// One Messages reply holding a single block.
    fn blocks(start: &Value, delta: &Value, stop: &str) -> Reply {
        Reply::events(&[
            json!({"type":"message_start","message":{"id":"m","role":"assistant","content":[],
                "usage":{"input_tokens":1,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":start}),
            json!({"type":"content_block_delta","index":0,"delta":delta}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":stop},"usage":{"output_tokens":9}}),
            json!({"type":"message_stop"}),
        ])
    }

    /// The base address the preset's own has the shape of.
    fn base(self, address: &str) -> String {
        match self {
            Self::Messages => address.to_owned(),
            Self::Gemini => format!("{address}/v1beta"),
            Self::Chat | Self::Responses => format!("{address}/v1"),
        }
    }

    /// Counts the images in a request, each in the one form this dialect takes.
    fn images(self, body: &Value) -> usize {
        let mut found = 0_usize;
        let mut pending = vec![body];
        while let Some(value) = pending.pop() {
            let image = match self {
                Self::Chat => value["type"] == "image_url" && data_url(&value["image_url"]["url"]),
                Self::Messages => {
                    value["type"] == "image"
                        && value["source"]["type"] == "base64"
                        && value["source"]["media_type"] == "image/png"
                        && value["source"]["data"] == PIXEL_BASE64
                }
                Self::Responses => value["type"] == "input_image" && data_url(&value["image_url"]),
                Self::Gemini => {
                    value["inlineData"]["mimeType"] == "image/png"
                        && value["inlineData"]["data"] == PIXEL_BASE64
                }
            };
            found = found.saturating_add(usize::from(image));
            match value {
                Value::Array(items) => pending.extend(items),
                Value::Object(fields) => pending.extend(fields.values()),
                _ => {}
            }
        }
        found
    }
}

fn data_url(value: &Value) -> bool {
    value.as_str() == Some(&format!("data:image/png;base64,{PIXEL_BASE64}"))
}

/// A picture of one pixel.
const PIXEL: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, b'I', b'H', b'D', b'R', 0, 0, 0,
    1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1f, 0x15, 0xc4, 0x89, 0, 0, 0, 0x0a, b'I', b'D', b'A', b'T',
    0x78, 0x9c, 0x63, 0, 1, 0, 0, 5, 0, 1, 0x0d, 0x0a, 0x2d, 0xb4, 0, 0, 0, 0, b'I', b'E', b'N',
    b'D', 0xae, 0x42, 0x60, 0x82,
];
const PIXEL_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAACklEQVR4nGMAAQAABQABDQottAAAAABJRU5ErkJggg==";

const CHECKPOINT: &str = "## Goal\n- read the six files\n## Constraints\n- none\n## Decisions\n- none\n## State\n### Done\n- f1.txt to f6.txt were read\n### In progress\n- none\n### Blocked\n- none\n## Next steps\n- answer\n## Files that matter\n- none\n## Facts to keep\n- none";

/// Files the conversation reads before it is too long.
const FILES: usize = 6;

/// Starts the family's server: `reads` tool calls, then one refusal as too
/// long when there were any, then answers.
fn vendor(family: Family, reads: usize) -> RouteServer {
    let progress = Mutex::new((0_usize, reads == 0));
    RouteServer::start(move |asked| {
        if asked.method == "GET" {
            return Reply::missing();
        }
        if let Some(reason) = (family.refuses)(&asked.json()) {
            return Reply::error(
                400,
                &json!({"type":"error","error":{"type":"invalid_request_error","message":reason}}),
            );
        }
        if asked.body.contains("Write a checkpoint") {
            return family.wire.text(CHECKPOINT);
        }
        let mut progress = progress.lock().expect("progress");
        if progress.0 < reads {
            progress.0 = progress.0.saturating_add(1);
            return family.wire.read(progress.0);
        }
        if !progress.1 {
            progress.1 = true;
            return Reply::error(
                400,
                &serde_json::from_str(family.overflow).expect("an error body"),
            );
        }
        family.wire.text("All read.")
    })
}

/// Runs `ask` with a picture attached, and returns its result.
fn ask(family: Family, server: &RouteServer, schema: Option<&Value>) -> Value {
    let dir = tempfile::tempdir().expect("profile");
    let work = dir.path().join("work");
    std::fs::create_dir(&work).expect("workspace");
    std::fs::write(work.join("pixel.png"), PIXEL).expect("picture");
    for number in 1..=FILES {
        let lines: Vec<String> = (0..600)
            .map(|line| format!("line {line} of file {number}, lorem ipsum"))
            .collect();
        std::fs::write(work.join(format!("f{number}.txt")), lines.join("\n")).expect("file");
    }
    let mut extra = Vec::new();
    if let Some(schema) = schema {
        std::fs::write(work.join("schema.json"), schema.to_string()).expect("schema");
        extra = vec!["--output-schema", "schema.json"];
    }
    let output = Command::new(env!("CARGO_BIN_EXE_rune"))
        .isolated_env()
        .env("HOME", dir.path())
        .env("RUNE_HOME", dir.path().join("state"))
        .env("RUNE_CONFIG", dir.path().join("config.toml"))
        .env("RUNE_PROVIDER", family.preset)
        .env("RUNE_BASE_URL", family.wire.base(&server.address()))
        .env("RUNE_MODEL", family.model)
        .env("RUNE_API_KEY_ENV", "FAMILY_TEST_KEY")
        .env("FAMILY_TEST_KEY", "fixture-key")
        .env("RUNE_MODELS_DEV_URL", "http://127.0.0.1:9/none")
        // The conversation is short for a test, so the room kept for an answer
        // has to be small beside it.
        .env("RUNE_MAX_OUTPUT_TOKENS", "2048")
        .current_dir(&work)
        .args(["--permission-mode", "full-access"])
        .args(["ask", "--json", "--image", "pixel.png"])
        .args(extra)
        .arg("read the six files")
        .output()
        .expect("rune runs");
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|err| panic!("{}: {err}: {output:?}", family.model))
}

fn posts(server: &RouteServer) -> Vec<Asked> {
    server
        .asked()
        .into_iter()
        .filter(|asked| asked.method == "POST")
        .collect()
}

#[test]
fn a_conversation_with_an_image_outlives_the_window_in_every_family() {
    for family in FAMILIES {
        let server = vendor(*family, FILES);
        let result = ask(*family, &server, None);
        let sent = posts(&server);
        let sizes: Vec<usize> = sent.iter().map(|asked| asked.body.len()).collect();
        assert_eq!(
            result["final_output"], "All read.",
            "{}: {result}\nrequests of {sizes:?} bytes",
            family.model
        );
        // The refused request is the one after the last file, and it is
        // answered by asking for less, not by asking again.
        let refused = sizes[FILES];
        let last = *sizes.last().expect("a request");
        assert!(
            last < refused / 2,
            "{}: {refused} bytes were refused and {last} sent after: {sizes:?}",
            family.model
        );
        for asked in &sent {
            assert_eq!(
                (family.refuses)(&asked.json()),
                None,
                "{}: {}",
                family.model,
                asked.body
            );
        }
    }
}

/// The schema a request asks its answer to match, where its dialect has it.
fn enforced(wire: Wire, body: &Value) -> Option<Value> {
    let found = match wire {
        Wire::Chat => &body["response_format"]["json_schema"]["schema"],
        Wire::Messages => &body["output_config"]["format"]["schema"],
        Wire::Responses => &body["text"]["format"]["schema"],
        Wire::Gemini => &body["generationConfig"]["responseJsonSchema"],
    };
    (!found.is_null()).then(|| found.clone())
}

#[test]
fn an_answer_schema_reaches_the_providers_that_enforce_one() {
    let schema = json!({
        "type": "object",
        "properties": {"count": {"type": "integer", "minimum": 1}, "why": {"type": "string"}},
        "required": ["count"],
    });
    for family in FAMILIES {
        let server = {
            let wire = family.wire;
            RouteServer::start(move |asked| {
                if asked.method == "GET" {
                    Reply::missing()
                } else {
                    wire.text(r#"{"count":2}"#)
                }
            })
        };
        let result = ask(*family, &server, Some(&schema));
        assert_eq!(result["exit_code"], 0, "{}: {result}", family.model);
        assert_eq!(result["structured_output"]["count"], 2, "{result}");
        let body = posts(&server)[0].json();
        // The bound is not something every provider takes, so Rune alone
        // checks it, and an object has to be closed.
        let sent = enforced(family.wire, &body);
        let expected = json!({
            "type": "object",
            "properties": {"count": {"type": "integer"}, "why": {"type": "string"}},
            "required": ["count"],
            "additionalProperties": false,
        });
        let enforces = family.wire != Wire::Chat || family.preset == "openrouter";
        assert_eq!(sent, enforces.then_some(expected), "{}", family.model);
        // Either way the model is told the whole of it.
        let told = body.to_string();
        assert!(told.contains(r#"\"minimum\":1"#), "{}", family.model);
        // An optional field is refused by the strict form of these two.
        for strict in [
            &body["text"]["format"]["strict"],
            &body["response_format"]["json_schema"]["strict"],
        ] {
            assert_ne!(*strict, json!(true), "{}", family.model);
        }
    }
}

#[test]
fn an_image_reaches_every_family_that_sees_in_its_own_form() {
    for family in FAMILIES {
        let server = vendor(*family, 0);
        let result = ask(*family, &server, None);
        assert_eq!(
            result["final_output"], "All read.",
            "{}: {result}",
            family.model
        );
        let sent = posts(&server);
        let seen = family.wire.images(&sent[0].json());
        assert_eq!(seen, usize::from(family.sees), "{}", family.model);
        assert_eq!(
            sent[0].body.matches(PIXEL_BASE64).count(),
            usize::from(family.sees),
            "{}: the picture was sent in another form too",
            family.model
        );
    }
}

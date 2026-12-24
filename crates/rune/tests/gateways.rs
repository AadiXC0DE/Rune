//! What each gateway is sent beyond the plain dialect, and what is made of the
//! charge it reports.
#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod support;
use support::CommandExt as _;

use std::process::Command;

use rune_testkit::routes::{Asked, Reply, RouteServer};
use serde_json::{Value, json};

/// Reads the folder once, then answers. Each reply reports `usage`.
fn gateway(usage: Value) -> RouteServer {
    RouteServer::start(move |asked| {
        if asked.method == "GET" {
            return Reply::missing();
        }
        if asked.body.contains(r#""role":"tool""#) {
            return Reply::chat(&["Done."], &usage);
        }
        Reply::events(&[
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                "index":0,"id":"c1","type":"function",
                "function":{"name":"glob_files","arguments":"{\"pattern\":\"*\"}"}
            }]}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":usage}),
        ])
    })
}

/// One `ask` through `provider` at the server, and its result.
fn ask(server: &RouteServer, provider: &str, model: &str, more: &[&str]) -> Value {
    ask_with(server, provider, model, "", more)
}

/// The same with `config` as the user's settings.
fn ask_with(
    server: &RouteServer,
    provider: &str,
    model: &str,
    config: &str,
    more: &[&str],
) -> Value {
    let dir = tempfile::tempdir().expect("profile");
    let work = dir.path().join("work");
    std::fs::create_dir(&work).expect("workspace");
    std::fs::write(dir.path().join("config.toml"), config).expect("settings");
    let output = Command::new(env!("CARGO_BIN_EXE_rune"))
        .isolated_env()
        .env("HOME", dir.path())
        .env("RUNE_HOME", dir.path().join("state"))
        .env("RUNE_CONFIG", dir.path().join("config.toml"))
        .env("RUNE_PROVIDER", provider)
        .env("RUNE_BASE_URL", format!("{}/v1", server.address()))
        .env("RUNE_MODEL", model)
        .env("RUNE_API_KEY_ENV", "GATEWAY_TEST_KEY")
        .env("GATEWAY_TEST_KEY", "fixture-key")
        // No price list, and none to be fetched.
        .env("RUNE_MODELS_DEV_URL", "http://127.0.0.1:9/none")
        .current_dir(&work)
        .args(["--permission-mode", "full-access", "ask", "--json"])
        .args(more)
        .arg("list the files")
        .output()
        .expect("rune runs");
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| panic!("{err}: {output:?}"))
}

/// Asks to run a program no rule knows, which `auto` mode has reviewed.
fn asks_for_a_review() -> RouteServer {
    RouteServer::start(|asked| {
        let usage = json!({"prompt_tokens": 9, "completion_tokens": 1});
        if asked.method == "GET" {
            return Reply::missing();
        }
        if asked.body.contains("vendor/small") || asked.body.contains(r#""role":"tool""#) {
            return Reply::chat(&["Done."], &usage);
        }
        Reply::events(&[
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                "index":0,"id":"c1","type":"function",
                "function":{"name":"shell","arguments":"{\"action\":\"run\",\"command\":\"frobnicate --all\"}"}
            }]}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":usage}),
        ])
    })
}

/// Every request names the policy, the ones beside the conversation too: one
/// that did not would send the same code to anybody.
#[test]
fn a_data_policy_goes_with_every_request() {
    let auto = ["--permission-mode", "auto"];
    for (provider, policy, field, sent) in [
        (
            "openrouter",
            "no-retention",
            "/provider",
            json!({"data_collection": "deny", "zdr": true}),
        ),
        (
            "openrouter",
            "no-training",
            "/provider",
            json!({"data_collection": "deny"}),
        ),
        (
            "vercel",
            "no-retention",
            "/providerOptions/gateway",
            json!({"disallowPromptTraining": true, "zeroDataRetention": true}),
        ),
        (
            "vercel",
            "no-training",
            "/providerOptions/gateway",
            json!({"disallowPromptTraining": true}),
        ),
    ] {
        let server = asks_for_a_review();
        let config = format!(
            "review_model = \"vendor/small\"
[providers.{provider}]
data_policy = \"{policy}\"
"
        );
        ask_with(&server, provider, "vendor/model", &config, &auto);
        let bodies: Vec<Value> = posts(&server).iter().map(Asked::json).collect();
        let reviewed = |body: &&Value| body["model"] == "vendor/small";
        assert!(bodies.iter().any(|body| reviewed(&body)), "{bodies:?}");
        assert!(bodies.len() >= 3, "{bodies:?}");
        for body in &bodies {
            let mut found = body.pointer(field).cloned().unwrap_or_default();
            if let Some(options) = found.as_object_mut() {
                options.remove("caching");
            }
            assert_eq!(found, sent, "{provider} {policy}: {body}");
        }
    }
}

#[test]
fn a_data_policy_nobody_can_be_told_stops_the_run_before_a_request() {
    for (provider, policy, says) in [
        ("groq", "no-retention", "has no way to be told"),
        ("anthropic", "no-training", "has no way to be told"),
        ("openrouter", "none", "is not a data policy"),
    ] {
        let server = gateway(json!({}));
        let config = format!(
            "[providers.{provider}]
data_policy = \"{policy}\"
"
        );
        let result = ask_with(&server, provider, "vendor/model", &config, &[]);
        let error = result["error"].as_str().expect("an error");
        assert!(error.contains(says), "{error}");
        assert!(posts(&server).is_empty(), "{provider}");
    }
}

fn posts(server: &RouteServer) -> Vec<Asked> {
    server
        .asked()
        .into_iter()
        .filter(|asked| asked.method == "POST")
        .collect()
}

#[test]
fn a_conversation_keeps_one_name_and_another_gets_its_own() {
    for (provider, header) in [
        ("openrouter", "x-session-id"),
        ("vercel", "x-session-id"),
        ("opencode", "x-opencode-session"),
        ("opencode-go", "x-opencode-session"),
    ] {
        let server = gateway(json!({"prompt_tokens": 9, "completion_tokens": 1}));
        let first = ask(&server, provider, "vendor/model", &[]);
        ask(&server, provider, "vendor/model", &[]);
        let names: Vec<String> = posts(&server)
            .iter()
            .map(|asked| asked.header(header).expect(provider).to_owned())
            .collect();
        assert_eq!(names.len(), 4, "{provider}: two steps in each run");
        assert_eq!(names[0], names[1], "{provider}");
        assert_eq!(names[2], names[3], "{provider}");
        assert_ne!(names[0], names[2], "{provider}");
        let session = first["session_id"].as_str().expect("session");
        assert!(!names[0].contains(session), "{provider}: {}", names[0]);
        assert_eq!(names[0], rune_net::providers::conversation_named(session));
    }
}

#[test]
fn an_endpoint_that_documents_none_of_it_is_sent_none_of_it() {
    let server = gateway(json!({"prompt_tokens": 9, "completion_tokens": 1, "cost": 0.5}));
    let result = ask(&server, "chat_completions", "vendor/model", &[]);
    assert!(result.get("cost_usd").is_none(), "{result}");
    for asked in posts(&server) {
        for name in ["x-session-id", "x-opencode-session", "x-session-affinity"] {
            assert_eq!(asked.header(name), None, "{name}");
        }
        assert!(asked.json().get("providerOptions").is_none());
    }
}

#[test]
fn vercel_is_asked_to_cache_every_step() {
    let server = gateway(json!({"prompt_tokens": 9, "completion_tokens": 1}));
    ask(&server, "vercel", "anthropic/claude-sonnet-5.5", &[]);
    let sent = posts(&server);
    assert_eq!(sent.len(), 2);
    for asked in sent {
        assert_eq!(
            asked.json()["providerOptions"],
            json!({"gateway": {"caching": "auto"}})
        );
    }
}

#[test]
fn what_the_gateway_charged_is_the_cost_and_holds_the_run_to_its_limit() {
    let usage = json!({"prompt_tokens": 9, "completion_tokens": 1, "cost": 0.015});
    for provider in ["openrouter", "opencode"] {
        let server = gateway(usage.clone());
        let result = ask(&server, provider, "vendor/model", &[]);
        assert_eq!(result["cost_usd"], "0.030000", "{provider}: {result}");

        // One request reaches a cent, so there is no second, though no price
        // of this model is known.
        let server = gateway(usage.clone());
        let result = ask(&server, provider, "vendor/model", &["--max-cost", "0.01"]);
        assert_eq!(result["error_code"], "limit_exceeded", "{result}");
        assert_eq!(posts(&server).len(), 1, "{provider}");
    }
}

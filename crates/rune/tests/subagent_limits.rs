//! A subagent keeps to its parent's limits, and what it did is never lost.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod support;
use support::CommandExt as _;

use std::process::Command;

use rune_testkit::routes::{Asked, Reply, RouteServer};
use serde_json::{Value, json};

/// What the child is told to do, which marks its requests.
const TASK: &str = "CHILD TASK: read the files";

/// A dollar for a hundred thousand tokens either way, so a request that reports
/// 100 and 5 costs $0.00105.
const PRICES: &str = "prices = { input = 10000000, output = 10000000 }";

fn usage() -> Value {
    json!({"prompt_tokens": 100, "completion_tokens": 5})
}

struct Home(tempfile::TempDir);

impl Home {
    fn new(server: &RouteServer, model: &str, more: &str) -> Self {
        let dir = tempfile::tempdir().expect("profile");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                .expect("private profile");
        }
        std::fs::create_dir(dir.path().join("work")).expect("workspace");
        let config = format!(
            "provider = 'chat_completions'\nanonymous = true\nbase_url = '{}/v1'\n\
             permission_mode = 'full-access'\n{more}\n\
             [models.chat_completions]\nid = 'm'\n{model}\n",
            server.address()
        );
        rune_core::paths::write_private(
            camino::Utf8Path::from_path(&dir.path().join("config.toml")).expect("UTF-8"),
            &config,
        )
        .expect("config");
        Self(dir)
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.0.path().join("work").join(name);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("folder");
        std::fs::write(path, text).expect("file");
    }

    fn json(&self, args: &[&str]) -> Value {
        let dir = self.0.path();
        let output = Command::new(env!("CARGO_BIN_EXE_rune"))
            .isolated_env()
            .env("HOME", dir)
            .env("RUNE_HOME", dir.join("state"))
            .env("RUNE_CONFIG", dir.join("config.toml"))
            .current_dir(dir.join("work"))
            .args(args)
            .output()
            .expect("rune runs");
        serde_json::from_slice(&output.stdout).unwrap_or_else(|err| panic!("{err}: {output:?}"))
    }

    fn ask(&self) -> Value {
        self.json(&["ask", "--json", "Go."])
    }
}

fn messages(asked: &Asked) -> Vec<Value> {
    asked.json()["messages"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// Whether the child sent this request, rather than the agent that started it.
fn from_child(asked: &Asked) -> bool {
    messages(asked)
        .iter()
        .any(|message| message["role"] == "user" && message["content"].to_string().contains(TASK))
}

fn results(asked: &Asked) -> Vec<String> {
    messages(asked)
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].to_string())
        .collect()
}

/// A reply that says `text` and calls `name`.
fn call(id: &str, text: &str, name: &str, arguments: &Value) -> Reply {
    let mut events = Vec::new();
    if !text.is_empty() {
        events.push(json!({"choices":[{"index":0,"delta":{"content":text}}]}));
    }
    events.push(json!({"choices":[{"index":0,"delta":{"tool_calls":[{
        "index":0,"id":id,"type":"function",
        "function":{"name":name,"arguments":arguments.to_string()}
    }]}}]}));
    events.push(json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}));
    events.push(json!({"choices":[],"usage":usage()}));
    Reply::events(&events)
}

/// The agent's side: it starts one child with `extra` arguments, then answers.
fn parent(asked: &Asked, extra: &Value) -> Reply {
    if !results(asked).is_empty() {
        return Reply::chat(&["The child reported."], &usage());
    }
    let mut arguments = json!({"action": "run", "task": TASK});
    for (key, value) in extra.as_object().into_iter().flatten() {
        arguments[key] = value.clone();
    }
    call("start", "", "subagent", &arguments)
}

/// The requests to the model, without questions about the server.
fn chats(server: &RouteServer) -> Vec<Asked> {
    server
        .asked()
        .into_iter()
        .filter(|asked| asked.path == "/v1/chat/completions")
        .collect()
}

/// What the parent was told the child found.
fn reported(server: &RouteServer) -> String {
    chats(server)
        .iter()
        .rev()
        .find(|asked| !from_child(asked) && !results(asked).is_empty())
        .map(|asked| results(asked).join("\n"))
        .expect("the agent went on after its child")
}

#[test]
fn a_child_stops_at_the_run_s_spending_limit() {
    let server = RouteServer::start(|asked| {
        if !from_child(asked) {
            return parent(asked, &json!({}));
        }
        let done = results(asked).len();
        if done >= 30 {
            return Reply::chat(&["All read."], &usage());
        }
        call(
            &format!("c{done}"),
            "",
            "read_file",
            &json!({"path": format!("f{done}.txt")}),
        )
    });
    let home = Home::new(&server, PRICES, "limits = { session_spend_cents = 1 }");
    for index in 0..30 {
        home.write(&format!("f{index}.txt"), &format!("line {index}\n"));
    }
    let result = home.ask();
    assert_eq!(result["stop_reason"], "spend_limit", "{result}");
    // Ten requests of $0.00105 pass one cent; the tenth is the last.
    assert_eq!(chats(&server).len(), 10, "{result}");
    assert_eq!(result["cost_usd"], "0.010500", "{result}");
}

/// The size of a request beyond which the fake server refuses it, in bytes.
const REFUSED_BYTES: usize = 80_000;

#[test]
fn a_child_reads_past_a_small_window_and_finishes() {
    // The server states no window, so only the setting keeps the child under
    // it; the second server states a window smaller than the setting says.
    for (window, refusals) in [
        ("context_window = 20000", 0),
        ("context_window = 200000", 1),
    ] {
        let server = RouteServer::start(|asked| {
            if asked.body.len() > REFUSED_BYTES {
                return Reply::error(
                    400,
                    &json!({"error": {
                        "message": "This model's maximum context length is 20000 tokens.",
                        "code": "context_length_exceeded",
                    }}),
                );
            }
            if asked
                .body
                .contains("Reply with text only and call no tools")
            {
                let summary = "## Goal\n- read the files\n## Constraints\n- none\n## Decisions\n- none\n## State\n### Done\n- read parts\n### In progress\n- none\n### Blocked\n- none\n## Next steps\n- answer\n## Files that matter\n- f1.txt\n## Facts to keep\n- none";
                return Reply::chat(&[summary], &usage());
            }
            if !from_child(asked) {
                return parent(asked, &json!({}));
            }
            // The newest file read says which is next.
            let next = (1..=16)
                .rev()
                .find(|index| asked.body.contains(&format!("f{index}.txt")))
                .map_or(1, |index| index + 1);
            if next > 16 {
                return Reply::chat(&["CHILD ANSWER: all sixteen."], &json!({}));
            }
            call(
                &format!("c{next}"),
                "",
                "read_file",
                &json!({"path": format!("f{next}.txt")}),
            )
        });
        let home = Home::new(&server, window, "");
        for index in 1..=16 {
            home.write(
                &format!("f{index}.txt"),
                &format!("some words of file {index} to read\n").repeat(300),
            );
        }
        let result = home.ask();
        assert_eq!(result["final_output"], "The child reported.", "{result}");
        let report = reported(&server);
        assert!(report.contains("CHILD ANSWER"), "{window}: {report}");
        let refused = chats(&server)
            .iter()
            .filter(|asked| asked.body.len() > REFUSED_BYTES)
            .count();
        assert!(
            refused <= refusals,
            "{window}: {refused} requests were too long"
        );
    }
}

#[test]
fn a_child_that_fails_part_way_returns_what_it_found() {
    let server = RouteServer::start(|asked| {
        if !from_child(asked) {
            return parent(asked, &json!({}));
        }
        match results(asked).len() {
            0 => call(
                "c0",
                "I start with the lexer.",
                "read_file",
                &json!({"path": "lex.rs"}),
            ),
            1 => call(
                "c1",
                "The parser is called from lex.rs line 1.",
                "read_file",
                &json!({"path": "parse.rs"}),
            ),
            _ => Reply::error(400, &json!({"error": {"message": "FIXTURE_REFUSAL"}})),
        }
    });
    let home = Home::new(&server, "", "");
    home.write("lex.rs", "parse();\n");
    home.write("parse.rs", "fn parse() {}\n");
    let result = home.ask();
    assert_eq!(result["final_output"], "The child reported.", "{result}");
    let report = reported(&server);
    for part in [
        "child stopped early",
        "FIXTURE_REFUSAL",
        "I start with the lexer.",
        "The parser is called from lex.rs line 1.",
        "read_file lex.rs; read_file parse.rs",
    ] {
        assert!(report.contains(part), "{part}: {report}");
    }
}

#[test]
fn a_child_on_a_model_of_its_own_is_not_priced_as_the_run_s() {
    let server = RouteServer::start(|asked| {
        if from_child(asked) {
            return Reply::chat(&["Read."], &usage());
        }
        parent(asked, &json!({"model": "unpriced"}))
    });
    let home = Home::new(&server, PRICES, "");
    let result = home.ask();
    assert_eq!(result["final_output"], "The child reported.", "{result}");
    // Its request has no price, so the run has no total rather than a wrong one.
    assert_eq!(result["cost_usd"], Value::Null, "{result}");
    assert_eq!(result["unpriced_requests"], 1, "{result}");
    assert_eq!(result["usage"]["input_tokens"], 300, "{result}");
    let ledger = home.json(&["usage", "--json"]);
    assert_eq!(ledger["unpriced_requests"], 1, "{ledger}");
}

#[test]
fn rules_of_a_folder_reach_a_child_that_works_there() {
    let server = RouteServer::start(|asked| {
        if !from_child(asked) {
            return parent(asked, &json!({}));
        }
        if results(asked).is_empty() {
            return call("c0", "", "read_file", &json!({"path": "sub/a.txt"}));
        }
        Reply::chat(&["Read."], &usage())
    });
    let home = Home::new(&server, "", "");
    home.write("sub/AGENTS.md", "FOLDER RULE: tabs only.\n");
    home.write("sub/a.txt", "text\n");
    home.ask();
    let child: Vec<Asked> = chats(&server).into_iter().filter(from_child).collect();
    assert_eq!(child.len(), 2);
    assert!(!child[0].body.contains("FOLDER RULE"), "{}", child[0].body);
    assert!(
        results(&child[1])[0].contains("FOLDER RULE"),
        "{}",
        child[1].body
    );
}

//! A subagent on a model of its own, at the provider in use or at another one.
//!
//! The agent runs on `large` of `first`, which speaks chat completions. Its
//! children go to `small` of a second server, which speaks another dialect
//! unless a test says otherwise. Each has a key of its own.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

#[path = "support/editor.rs"]
mod editor;
mod support;
use editor::Editor;
use support::CommandExt as _;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use rune_testkit::routes::{Asked, Reply, RouteServer};
use serde_json::{Value, json};

/// What a child is told to do, which marks its requests.
const TASK: &str = "CHILD TASK: read the files";

const FIRST_KEY: &str = "first-fixture-key-0123456789";
const SECOND_KEY: &str = "second-fixture-key-9876543210";

/// The text of the tool when no model is set for children. It is part of every
/// request, so a change here costs every user a cached prompt.
const PLAIN_TEXT: &str = "Run a child task and return its result. It only reads; write: edit files in a copy, brought back when done. continue: earlier child, e.g. child-1. background: return now, the result follows. agent: profile or role.";

/// Tokens a request reports. The first provider asks $10 for a million, the
/// second $1, so a request costs $0.00105 there and $0.000105 here.
const INPUT: u64 = 100;
const OUTPUT: u64 = 5;

fn usage(asked: &Asked, input: u64) -> Value {
    if anthropic(asked) {
        json!({"input_tokens": input, "output_tokens": OUTPUT})
    } else {
        json!({"prompt_tokens": input, "completion_tokens": OUTPUT})
    }
}

/// Whether a request is in the dialect of the second server.
fn anthropic(asked: &Asked) -> bool {
    asked.path.ends_with("/messages")
}

/// Whether a request is one to a model, in either dialect.
fn is_chat(asked: &Asked) -> bool {
    anthropic(asked) || asked.path.ends_with("/chat/completions")
}

/// Whether a child sent this request.
fn from_child(asked: &Asked) -> bool {
    asked.json()["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|message| message["role"] == "user" && message["content"].to_string().contains(TASK))
}

/// The results of tool calls in a request, in either dialect.
fn results(asked: &Asked) -> Vec<String> {
    let body = asked.json();
    let mut found = Vec::new();
    for message in body["messages"].as_array().into_iter().flatten() {
        if message["role"] == "tool" {
            found.push(message["content"].to_string());
        }
        for part in message["content"].as_array().into_iter().flatten() {
            if part["type"] == "tool_result" {
                found.push(part["content"].to_string());
            }
        }
    }
    found
}

/// An answer that says `text`, in the dialect it was asked in.
fn say(asked: &Asked, text: &str, input: u64) -> Reply {
    if !anthropic(asked) {
        return Reply::chat(&[text], &usage(asked, input));
    }
    Reply::events(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": input, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": OUTPUT}}),
        json!({"type": "message_stop"}),
    ])
}

/// An answer that calls `name`, in the dialect it was asked in.
fn call(asked: &Asked, id: &str, name: &str, arguments: &Value, input: u64) -> Reply {
    if !anthropic(asked) {
        return Reply::events(&[
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                "index":0,"id":id,"type":"function",
                "function":{"name":name,"arguments":arguments.to_string()}
            }]}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":usage(asked, input)}),
        ]);
    }
    Reply::events(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": input, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": arguments.to_string()}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": OUTPUT}}),
        json!({"type": "message_stop"}),
    ])
}

fn start(extra: &Value) -> Value {
    let mut arguments = json!({"action": "run", "task": TASK});
    for (key, value) in extra.as_object().into_iter().flatten() {
        arguments[key] = value.clone();
    }
    arguments
}

/// The first server. The agent makes these calls to `subagent`, one a step, and
/// answers; a child that comes here answers at once.
fn first(calls: Vec<Value>) -> RouteServer {
    RouteServer::start(move |asked| {
        if !is_chat(asked) {
            return Reply::missing();
        }
        if from_child(asked) {
            return say(asked, "READ BY THE FIRST.", INPUT);
        }
        let done = results(asked).len();
        match calls.get(done) {
            Some(arguments) => call(asked, &format!("p{done}"), "subagent", arguments, INPUT),
            None => say(asked, "The child reported.", INPUT),
        }
    })
}

/// The second server. It reads `files` files one after the other, answers, and
/// reports `input` tokens for each request.
fn second(files: usize, input: u64) -> RouteServer {
    RouteServer::start(move |asked| {
        if asked.path.contains("/models") {
            return Reply::json(&json!({"data": [{"id": "small"}, {"id": "other"}]}));
        }
        if !is_chat(asked) {
            return Reply::missing();
        }
        if asked
            .body
            .contains("Reply with text only and call no tools")
        {
            return say(asked, SUMMARY, input);
        }
        // The newest file read says which is next, also after a summary.
        let next = (0..files)
            .rev()
            .find(|index| asked.body.contains(&format!("f{index}.txt")))
            .map_or(0, |index| index.saturating_add(1));
        if next >= files {
            return say(asked, "READ BY THE SECOND.", input);
        }
        let arguments = json!({"path": format!("f{next}.txt")});
        call(asked, &format!("c{next}"), "read_file", &arguments, input)
    })
}

const SUMMARY: &str = "## Goal\n- read the files\n## Constraints\n- none\n## Decisions\n- none\n## State\n### Done\n- read parts\n### In progress\n- none\n### Blocked\n- none\n## Next steps\n- answer\n## Files that matter\n- f1.txt\n## Facts to keep\n- none";

/// The requests to a model a server got.
fn chats(server: &RouteServer) -> Vec<Asked> {
    server.asked().into_iter().filter(is_chat).collect()
}

/// What the agent was told of its last call.
fn told(server: &RouteServer) -> String {
    let last = chats(server)
        .into_iter()
        .rfind(|asked| !from_child(asked))
        .expect("a request of the agent");
    results(&last).pop().expect("a result")
}

/// The text of the `subagent` tool in a request.
fn tool_text(asked: &Asked) -> String {
    asked.json()["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|tool| &tool["function"])
        .find(|tool| tool["name"] == "subagent")
        .and_then(|tool| tool["description"].as_str())
        .expect("the tool")
        .to_owned()
}

/// A profile connected to `first`, in use, and to a second provider.
struct Home {
    root: tempfile::TempDir,
}

impl Home {
    fn new(first: &RouteServer, second: &RouteServer, more: &str) -> Self {
        Self::with(first, ("anthropic", &second.address()), more)
    }

    fn with(first: &RouteServer, (name, address): (&str, &str), more: &str) -> Self {
        let root = tempfile::tempdir().expect("profile");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))
                .expect("private profile");
        }
        let state = camino::Utf8PathBuf::from_path_buf(root.path().join("state")).expect("utf8");
        std::fs::create_dir(root.path().join("work")).expect("workspace");
        rune_core::paths::create_dir_private(&state).expect("state");
        let known = json!({"version": 1, "providers": {
            "first": {
                "base_url": format!("{}/v1", first.address()),
                "models": [{"id": "large", "context_window": 200_000}],
            },
            name: {
                "base_url": address,
                "models": [{"id": "small", "context_window": 20_000}],
            },
        }});
        rune_core::paths::write_private(&state.join("connections.json"), &known.to_string())
            .expect("connections");
        rune_core::paths::write_private(
            &state.with_file_name("config.toml"),
            &format!(
                "provider = 'first'\nbase_url = '{}/v1'\n{more}\n\
                 [models.first]\nid = 'large'\ncontext_window = 200000\n\
                 prices = {{ input = 10000000, output = 10000000 }}\n\
                 [models.{name}]\nid = 'small'\ncontext_window = 20000\n\
                 prices = {{ input = 1000000, output = 1000000 }}\n",
                first.address()
            ),
        )
        .expect("configuration");
        let home = Self { root };
        home.key("first", FIRST_KEY);
        home.key(name, SECOND_KEY);
        for index in 0..6 {
            home.write(&format!("f{index}.txt"), &format!("text {index}\n"));
        }
        home
    }

    /// Stores the key of a provider, as `rune connect` does.
    fn key(&self, provider: &str, key: &str) {
        let state = self.root.path().join("state");
        let paths =
            rune_core::paths::Paths::resolve(state.to_str(), None, None, None, state.to_str());
        rune_net::auth::store(&paths, provider, key).expect("a stored key");
    }

    fn work(&self) -> PathBuf {
        self.root.path().join("work")
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.work().join(name);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("folder");
        std::fs::write(path, text).expect("file");
    }

    fn command(&self, args: &[&str]) -> Command {
        let root = self.root.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_rune"));
        command
            .isolated_env()
            .with_external_programs()
            .env("HOME", root)
            .env("RUNE_HOME", root.join("state"))
            .env("RUNE_CONFIG", root.join("config.toml"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("RUNE_ALLOW_UNSANDBOXED", "1")
            .current_dir(self.work())
            .args(args);
        command
    }

    fn output(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("rune runs")
    }

    fn json(&self, args: &[&str]) -> Value {
        parsed(&self.output(args))
    }

    fn ask(&self) -> Value {
        self.json(&["ask", "--json", "Go."])
    }

    /// Types these lines into a session and returns what it showed.
    fn session(&self, lines: &str) -> String {
        let mut child = self
            .command(&["--accessible"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("rune");
        child
            .stdin
            .take()
            .expect("input")
            .write_all(lines.as_bytes())
            .expect("typed");
        let output = child.wait_with_output().expect("output");
        [output.stdout, output.stderr]
            .map(|shown| String::from_utf8_lossy(&shown).into_owned())
            .concat()
    }
}

fn parsed(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| panic!("{err}: {output:?}"))
}

const SET: &str = "child_model = 'anthropic::small'";

#[test]
fn a_child_goes_to_its_provider_with_that_provider_s_key_shape_and_price() {
    let (one, two) = (first(vec![start(&json!({}))]), second(1, INPUT));
    let home = Home::new(&one, &two, SET);
    let output = home.output(&["ask", "--json", "Go."]);
    let result = parsed(&output);
    assert_eq!(result["final_output"], "The child reported.", "{result}");

    let (ours, theirs) = (chats(&one), chats(&two));
    assert_eq!((ours.len(), theirs.len()), (2, 2), "{result}");
    for asked in one.asked() {
        assert_eq!(
            asked.header("authorization"),
            Some(format!("Bearer {FIRST_KEY}").as_str())
        );
        let all = format!("{:?}{}", asked.headers, asked.body);
        assert!(!all.contains(SECOND_KEY), "{all}");
    }
    for asked in two.asked() {
        assert_eq!(asked.header("x-api-key"), Some(SECOND_KEY));
        assert_eq!(asked.header("authorization"), None);
        assert!(!format!("{:?}{}", asked.headers, asked.body).contains(FIRST_KEY));
        let body = asked.json();
        assert_eq!(body["model"], "small");
        // The dialect's own shape, with its own marks for the prompt cache.
        assert!(body["system"].is_array(), "{body}");
        assert!(body["tools"][0]["input_schema"].is_object(), "{body}");
        assert!(asked.body.contains("cache_control"), "{body}");
    }

    let report = told(&one);
    assert!(report.contains("READ BY THE SECOND."), "{report}");
    assert!(report.contains("child-1 (small on anthropic)"), "{report}");
    let text = tool_text(&ours[0]);
    assert!(
        text.starts_with(PLAIN_TEXT) && text.contains("anthropic::small"),
        "{text}"
    );

    // Two requests at each price.
    assert_eq!(result["cost_usd"], "0.002310", "{result}");
    let children = &result["subagent_usage"];
    assert_eq!(children.as_array().map(Vec::len), Some(1), "{result}");
    assert_eq!(children[0]["provider"], "anthropic");
    assert_eq!(children[0]["model"], "small");
    assert_eq!(children[0]["requests"], 2);
    assert_eq!(children[0]["usage"]["input_tokens"], 200);
    assert_eq!(children[0]["cost_usd"], "0.000210");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(
        said.contains("subagent 1 runs on small on anthropic"),
        "{said}"
    );

    let ledger = home.json(&["usage", "--json"]);
    assert_eq!(ledger["total_cost"], "0.002310", "{ledger}");
    let there = &ledger["by_provider"]["anthropic"]["small"];
    assert_eq!(there["requests"], 2, "{ledger}");
    assert_eq!(there["total_cost"], "0.000210", "{ledger}");
    let text = String::from_utf8(home.output(&["usage"]).stdout).expect("text");
    assert!(text.contains("small on anthropic: 2 requests"), "{text}");
}

#[test]
fn nothing_changes_when_no_model_is_set() {
    let bodies = |more: &str| {
        let (one, two) = (first(vec![start(&json!({}))]), second(0, INPUT));
        let home = Home::new(&one, &two, more);
        let result = home.ask();
        assert_eq!(result["final_output"], "The child reported.", "{result}");
        assert!(two.asked().is_empty(), "{more}");
        let place = home.root.path().file_name().expect("a name").to_owned();
        let sent: Vec<Value> = chats(&one)
            .iter()
            .map(|asked| {
                let body = asked.body.replace(place.to_str().expect("utf8"), "HOME");
                let mut body: Value = serde_json::from_str(&body).expect("a body");
                // The name of the conversation, which is new for each.
                for name in ["prompt_cache_key", "session_id", "user", "metadata"] {
                    body.as_object_mut().expect("an object").remove(name);
                }
                body
            })
            .collect();
        assert_eq!(sent.len(), 3, "{result}");
        let text = tool_text(&chats(&one)[0]);
        assert_eq!(text, PLAIN_TEXT, "{more}");
        assert!(told(&one).contains("child child-1: "), "{}", told(&one));
        sent
    };
    // What is set is what children run on anyway.
    let session = bodies("");
    assert_eq!(session, bodies("child_model = 'large'"));
    assert_eq!(session, bodies("child_model = 'first::large'"));
}

#[test]
fn a_spending_limit_counts_the_agent_and_its_children_together() {
    // $0.00105 for the agent and $0.003005 for each request of the child pass
    // one cent with the third.
    let (one, two) = (first(vec![start(&json!({}))]), second(6, 3_000));
    let home = Home::new(
        &one,
        &two,
        &format!("{SET}\nlimits = {{ session_spend_cents = 1 }}"),
    );
    let result = home.ask();
    assert_eq!(result["stop_reason"], "spend_limit", "{result}");
    assert_eq!((chats(&one).len(), chats(&two).len()), (1, 3), "{result}");
    assert_eq!(result["cost_usd"], "0.010065", "{result}");
}

/// The size of a request a window of 20,000 tokens has room for, in bytes.
const SMALL_BYTES: usize = 80_000;

#[test]
fn a_child_keeps_to_the_window_of_its_own_model() {
    let (one, two) = (first(vec![start(&json!({}))]), second(6, INPUT));
    let home = Home::new(&one, &two, SET);
    for index in 0..6 {
        let line = format!("some words of file {index} to read\n");
        home.write(&format!("f{index}.txt"), &line.repeat(600));
    }
    // What the variable says is said of the agent's model.
    let output = home
        .command(&["ask", "--json", "Go."])
        .env("RUNE_CONTEXT_WINDOW", "200000")
        .output()
        .expect("rune runs");
    let result = parsed(&output);
    assert!(told(&one).contains("READ BY THE SECOND."), "{result}");
    let there = chats(&two);
    assert!(
        there
            .iter()
            .any(|asked| asked.body.contains("Reply with text only")),
        "nothing was summarized: {result}"
    );
    for asked in &there {
        assert!(asked.body.len() < SMALL_BYTES, "{}", asked.body.len());
        assert_eq!(asked.json()["model"], "small");
    }
    assert_eq!(chats(&one).len(), 2, "a summary went to the agent's model");
}

#[test]
fn a_data_policy_holds_for_the_provider_it_is_written_for() {
    let routing = |asked: &Asked| asked.json()["provider"].clone();
    for (more, agent, child) in [
        (
            "[providers.openrouter]\ndata_policy = 'no-training'",
            Value::Null,
            json!("deny"),
        ),
        ("", Value::Null, Value::Null),
    ] {
        let (one, two) = (first(vec![start(&json!({}))]), second(0, INPUT));
        let home = Home::with(
            &one,
            ("openrouter", &format!("{}/v1", two.address())),
            &format!("child_model = 'openrouter::small'\n{more}"),
        );
        let result = home.ask();
        assert_eq!(chats(&two).len(), 1, "{result}");
        assert_eq!(routing(&chats(&one)[0])["data_collection"], agent);
        assert_eq!(routing(&chats(&two)[0])["data_collection"], child);
    }

    // One that cannot be told of it is sent nothing.
    let (one, two) = (first(vec![start(&json!({}))]), second(0, INPUT));
    let home = Home::new(
        &one,
        &two,
        &format!("{SET}\n[providers.anthropic]\ndata_policy = 'no-retention'"),
    );
    let result = home.ask();
    assert!(two.asked().is_empty(), "{result}");
    assert!(told(&one).contains("nothing was sent"), "{}", told(&one));
}

#[test]
fn the_call_wins_over_the_profile_and_the_profile_over_the_setting() {
    let reader = json!({"agent": "reader"});
    let calls = vec![
        start(&reader),
        start(&json!({"agent": "reader", "model": "anthropic::small", "effort": "low"})),
        start(&json!({"model": "first::large"})),
        // The model that is set, by its name alone.
        start(&json!({"model": "small"})),
        start(&json!({})),
    ];
    let count = calls.len();
    let (one, two) = (first(calls), second(0, INPUT));
    let home = Home::new(&one, &two, &format!("{SET}\nchild_effort = 'medium'"));
    let agents = home.root.path().join("state/agents");
    for folder in [agents, home.root.path().join("config/rune/agents")] {
        std::fs::create_dir_all(&folder).expect("profiles");
        std::fs::write(
            folder.join("reader.md"),
            "---\ndescription: Reads\nmodel: anthropic::other\neffort: high\n---\nREADER RULE\n",
        )
        .expect("profile");
    }
    let result = home.ask();
    assert_eq!(result["steps"], count.saturating_add(1), "{result}");
    let models: Vec<Value> = chats(&two)
        .iter()
        .map(|asked| asked.json()["model"].clone())
        .collect();
    assert_eq!(models, ["other", "small", "small", "small"], "{result}");
    assert!(chats(&two)[0].body.contains("READER RULE"));
    let here: Vec<Asked> = chats(&one).into_iter().filter(from_child).collect();
    assert_eq!(here.len(), 1, "{result}");
    assert_eq!(here[0].json()["model"], "large");
    let listed = String::from_utf8(home.output(&["agents"]).stdout).expect("text");
    assert!(listed.contains("on anthropic::other"), "{listed}");
}

#[test]
fn a_flag_wins_over_a_variable_and_a_variable_over_the_file() {
    let run = |variable: Option<&str>, flags: &[&str]| {
        let (one, two) = (first(vec![start(&json!({}))]), second(0, INPUT));
        let home = Home::new(&one, &two, SET);
        let mut command = home.command(&["ask", "--json"]);
        command.args(flags).arg("Go.");
        if let Some(variable) = variable {
            command.env("RUNE_CHILD_MODEL", variable);
        }
        let output = command.output().expect("rune runs");
        let served = chats(&two);
        served.first().map_or_else(
            || format!("{output:?}"),
            |asked| asked.json()["model"].as_str().unwrap_or("").to_owned(),
        )
    };
    assert_eq!(run(None, &[]), "small");
    assert_eq!(run(Some("anthropic::other"), &[]), "other");
    let flag = ["--child-model", "anthropic::small"];
    assert_eq!(run(Some("anthropic::other"), &flag), "small");
}

#[test]
fn a_file_of_the_project_cannot_send_work_to_another_provider() {
    let (one, two) = (
        first(vec![
            start(&json!({"agent": "reader"})),
            start(&json!({"model": "anthropic::small"})),
        ]),
        second(0, INPUT),
    );
    let home = Home::new(&one, &two, "");
    home.write(".rune.toml", "child_model = 'anthropic::small'\n");
    home.write(
        ".rune/agents/reader.md",
        "---\ndescription: Reads\nmodel: anthropic::small\n---\nRead.\n",
    );
    let result = home.ask();
    assert!(two.asked().is_empty(), "{result}");
    let last = chats(&one).pop().expect("the last request");
    let answers = results(&last);
    assert!(
        answers[0].contains("a profile of the project"),
        "{answers:?}"
    );
    // What the project tells the model can end up in a call. Nobody is there to
    // be asked about it.
    assert!(answers[1].contains("was not run"), "{answers:?}");
    let text = tool_text(&chats(&one)[0]);
    assert_eq!(text, PLAIN_TEXT);
}

#[test]
fn a_call_may_name_another_provider_where_the_user_allows_it() {
    for more in [
        "permission_mode = 'full-access'",
        "[[permission.rules]]\ntool = 'subagent'\nmatch = 'anthropic::*'\ndecision = 'allow'",
    ] {
        let (one, two) = (
            first(vec![start(&json!({"model": "anthropic::small"}))]),
            second(0, INPUT),
        );
        let home = Home::new(&one, &two, more);
        let result = home.ask();
        assert_eq!(chats(&two).len(), 1, "{more}: {result}");
        assert_eq!(chats(&two)[0].header("x-api-key"), Some(SECOND_KEY));
    }
}

#[test]
fn a_model_that_cannot_be_used_is_told_before_anything_is_sent() {
    for (named, why, asks) in [
        ("third::x", "third is not connected", 0),
        // Asked for its list, and sent no work.
        ("anthropic::nope", "does not list a model `nope`", 1),
        ("anthropic::", "no model of anthropic is named", 0),
    ] {
        let calls = vec![start(&json!({})), start(&json!({"model": "first::large"}))];
        let (one, two) = (first(calls), second(0, INPUT));
        let home = Home::new(&one, &two, &format!("child_model = '{named}'"));
        let output = home.output(&["ask", "--json", "Go."]);
        let result = parsed(&output);
        assert!(chats(&two).is_empty(), "{named}: {result}");
        assert_eq!(two.asked().len(), asks, "{named}: {:?}", two.lines());
        let last = chats(&one).pop().expect("the last request");
        let answers = results(&last);
        assert!(answers[0].contains(why), "{named}: {answers:?}");
        // What it can do instead works.
        assert!(answers[0].contains("first::large"), "{named}: {answers:?}");
        assert!(answers[1].contains("READ BY THE FIRST."), "{answers:?}");
        if asks == 0 && !named.starts_with("anthropic") {
            let said = String::from_utf8_lossy(&output.stderr);
            assert!(said.contains("rune connect third"), "{said}");
        }
    }
}

#[test]
fn an_error_of_the_other_provider_says_whose_it_is() {
    let one = first(vec![start(&json!({}))]);
    let two = RouteServer::start(|asked| {
        if !is_chat(asked) {
            return Reply::missing();
        }
        Reply::error(
            401,
            &json!({"type": "error", "error": {"type": "authentication_error", "message": "invalid x-api-key"}}),
        )
    });
    let home = Home::new(&one, &two, SET);
    let result = home.ask();
    assert_eq!(result["final_output"], "The child reported.", "{result}");
    assert!(
        told(&one).contains("small on anthropic: "),
        "{}",
        told(&one)
    );
}

#[test]
fn offline_a_child_runs_only_on_this_machine() {
    // Both servers are on this machine.
    let (one, two) = (first(vec![start(&json!({}))]), second(0, INPUT));
    let home = Home::new(&one, &two, SET);
    let result = home.json(&["--offline", "ask", "--json", "Go."]);
    assert_eq!(chats(&two).len(), 1, "{result}");

    let one = first(vec![start(&json!({}))]);
    let home = Home::with(&one, ("anthropic", "https://api.invalid"), SET);
    let result = home.json(&["--offline", "ask", "--json", "Go."]);
    assert_eq!(result["final_output"], "The child reported.", "{result}");
    let report = told(&one);
    assert!(report.contains("offline"), "{report}");
}

#[test]
fn a_child_goes_on_where_it_was_after_its_session_moved() {
    let (one, two) = (
        first(vec![start(&json!({}))]),
        RouteServer::start(|asked| {
            if !is_chat(asked) {
                return Reply::missing();
            }
            if from_child(asked) {
                return say(asked, "READ BY THE SECOND.", INPUT);
            }
            // The agent, once its session is here.
            if asked.body.contains("child-1: ") || results(asked).len() > 1 {
                return say(asked, "Done.", INPUT);
            }
            let more = json!({"action": "run", "continue": "child-1", "task": "MORE WORK"});
            call(asked, "again", "subagent", &more, INPUT)
        }),
    );
    let home = Home::new(&one, &two, SET);
    let shown = home.session("Go.\n/cost\n/model small\nGo on.\n/quit\n");
    let child: Vec<Asked> = chats(&two).into_iter().filter(from_child).collect();
    assert_eq!(child.len(), 2, "{shown}");
    assert!(child[1].body.contains("MORE WORK"), "{}", child[1].body);
    assert!(child[1].body.contains("READ BY THE SECOND."));
    assert!(
        shown.contains("subagent 1 (small on anthropic) started"),
        "{shown}"
    );
    assert!(shown.contains("small on anthropic   1 req"), "{shown}");
}

#[test]
fn a_child_of_a_resumed_session_uses_what_is_set_now() {
    let (one, two) = (first(vec![start(&json!({}))]), second(0, INPUT));
    let home = Home::new(&one, &two, "");
    let before = home.ask();
    assert!(two.asked().is_empty(), "{before}");
    let session = before["session_id"].as_str().expect("a session").to_owned();

    // The same session, whose agent starts a child in its second turn.
    let sent = chats(&one).len();
    home.output(&["ask", "--resume", &session, "--json", "Again."]);
    assert_eq!(
        chats(&one).len(),
        sent.saturating_add(1),
        "the first call is done"
    );
    let again = RouteServer::start(|asked| {
        if !is_chat(asked) {
            return Reply::missing();
        }
        if results(asked).len() > 1 {
            return say(asked, "Done.", INPUT);
        }
        call(asked, "later", "subagent", &start(&json!({})), INPUT)
    });
    let output = home
        .command(&["ask", "--resume", &session, "--json", "Again."])
        .env("RUNE_BASE_URL", format!("{}/v1", again.address()))
        .env("RUNE_CHILD_MODEL", "anthropic::small")
        .output()
        .expect("rune runs");
    assert_eq!(chats(&two).len(), 1, "{output:?}");
}

fn git(folder: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .current_dir(folder)
        .output()
        .expect("git");
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn a_child_elsewhere_changes_files_and_works_in_the_background() {
    for background in [false, true] {
        let one = RouteServer::start(move |asked| {
            if !is_chat(asked) {
                return Reply::missing();
            }
            if results(asked).is_empty() {
                let extra = json!({"write": true, "background": background});
                return call(asked, "p0", "subagent", &start(&extra), INPUT);
            }
            say(asked, "The child reported.", INPUT)
        });
        let two = RouteServer::start(|asked| {
            if !is_chat(asked) {
                return Reply::missing();
            }
            if results(asked).is_empty() {
                let file = json!({"path": "made.txt", "content": "made there\n"});
                return call(asked, "c0", "write_file", &file, INPUT);
            }
            say(asked, "Written.", INPUT)
        });
        let home = Home::new(&one, &two, SET);
        git(&home.work(), &["init", "-q"]);
        git(&home.work(), &["add", "."]);
        git(&home.work(), &["commit", "-qm", "start"]);
        let result = home.ask();
        assert!(chats(&two).len() >= 2, "{background}: {result}");
        let made = std::fs::read_to_string(home.work().join("made.txt"));
        assert_eq!(made.ok().as_deref(), Some("made there\n"), "{result}");
        assert_eq!(result["subagent_usage"][0]["provider"], "anthropic");
    }
}

#[test]
fn a_command_of_a_child_does_not_see_the_key_it_runs_on() {
    let one = first(vec![start(&json!({"write": true}))]);
    let two = RouteServer::start(|asked| {
        if !is_chat(asked) {
            return Reply::missing();
        }
        if results(asked).is_empty() {
            let command = if cfg!(windows) {
                "Write-Output \"key<$env:ANTHROPIC_API_KEY>\""
            } else {
                "echo \"key<$ANTHROPIC_API_KEY>\""
            };
            let shell = json!({"action": "run", "command": command});
            return call(asked, "c0", "shell", &shell, INPUT);
        }
        say(asked, "Done.", INPUT)
    });
    let home = Home::new(
        &one,
        &two,
        &format!(
            "{SET}
permission_mode = 'full-access'
shell_env = ['ANTHROPIC_API_KEY']"
        ),
    );
    git(&home.work(), &["init", "-q"]);
    git(&home.work(), &["add", "."]);
    git(&home.work(), &["commit", "-qm", "start"]);
    let output = home
        .command(&["ask", "--json", "Go."])
        .env("ANTHROPIC_API_KEY", SECOND_KEY)
        // Only read on Windows, where a test may be started from another shell.
        .env("RUNE_SHELL", "powershell")
        .output()
        .expect("rune runs");
    let printed = results(&chats(&two)[1]).join("");
    assert!(printed.contains("key<>"), "{printed}: {output:?}");
}

#[test]
fn an_editor_names_the_model_and_counts_what_it_costs() {
    let (one, two) = (first(vec![start(&json!({}))]), second(1, INPUT));
    let home = Home::new(&one, &two, SET);
    let mut editor = Editor::over(home.command(&["acp"]));
    let folder = json!({"cwd": home.work(), "mcpServers": []});
    let session = editor.call(2, "session/new", &folder)["sessionId"].clone();
    editor.say(3, &session, "Go.");
    assert_eq!(chats(&two).len(), 2);
    assert_eq!(chats(&two)[0].header("x-api-key"), Some(SECOND_KEY));
    let updates = json!(editor.updates).to_string();
    assert!(updates.contains("runs on small on anthropic"), "{updates}");
    let state = editor.call(4, "_rune/session/state", &json!({"sessionId": session}));
    assert_eq!(state["usage"]["costUsd"], "0.002310", "{state}");
}

#[test]
fn an_editor_is_asked_before_work_goes_to_a_provider_nobody_chose() {
    for (answer, served) in [("allow_once", 1), ("reject_once", 0)] {
        let (one, two) = (
            first(vec![start(&json!({"model": "anthropic::small"}))]),
            second(0, INPUT),
        );
        let home = Home::new(&one, &two, "");
        let mut editor = Editor::over(home.command(&["acp"]));
        editor.answer = answer;
        let folder = json!({"cwd": home.work(), "mcpServers": []});
        let session = editor.call(2, "session/new", &folder)["sessionId"].clone();
        editor.say(3, &session, "Go.");
        assert_eq!(editor.asked.len(), 1, "{:?}", editor.asked);
        assert!(editor.asked[0].contains("anthropic::small"));
        assert_eq!(chats(&two).len(), served, "{answer}");
    }
}

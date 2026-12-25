//! A long prompt has other prices than a short one, wherever its cost is shown
//! and wherever it is held against a limit.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod support;
use support::CommandExt as _;
#[path = "support/editor.rs"]
mod editor;
use editor::Editor;

use std::io::Write as _;
use std::process::{Command, Stdio};

use rune_testkit::routes::{Asked, Reply, RouteServer};
use serde_json::{Value, json};

/// A dollar a million in, two out and a tenth from the cache, all of it five
/// times as much once the prompt is over 100,000 tokens.
const LIST: &str = r#"{"mistral":{"models":{"m":{
    "limit":{"context":1000000,"output":4000},
    "cost":{"input":1,"output":2,"cache_read":0.1,"tiers":[
        {"input":5,"output":10,"cache_read":0.5,"tier":{"type":"context","size":100000}}]}}}}}"#;

/// What [`short`] costs.
const SHORT: u64 = 62_000;

/// What [`long`] costs. At the ordinary prices it would be 26,000.
const LONG: u64 = 130_000;

fn short() -> Value {
    json!({"prompt_tokens": 60_000, "completion_tokens": 1_000})
}

fn long() -> Value {
    json!({"prompt_tokens": 150_000, "completion_tokens": 1_000,
           "prompt_tokens_details": {"cached_tokens": 140_000}})
}

fn call(id: usize, name: &str, arguments: &Value, usage: &Value) -> Reply {
    Reply::events(&[
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{
            "index":0,"id":format!("c{id}"),"type":"function",
            "function":{"name":name,"arguments":arguments.to_string()}
        }]}}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        json!({"choices":[],"usage":usage}),
    ])
}

fn results(asked: &Asked) -> usize {
    asked.body.matches("\"role\":\"tool\"").count()
}

/// Reads two files with short prompts, which together are over the size, and
/// answers after a long one. With `steps` it goes on reading after that.
fn reading(steps: usize) -> RouteServer {
    RouteServer::start(move |asked| {
        let done = results(asked);
        let usage = if done == 2 { long() } else { short() };
        if done >= steps {
            return Reply::chat(&["Answered."], &usage);
        }
        call(
            done,
            "read_file",
            &json!({"path": format!("f{done}.txt")}),
            &usage,
        )
    })
}

struct Home {
    root: tempfile::TempDir,
    server: RouteServer,
}

impl Home {
    fn new(server: RouteServer, config: &str) -> Self {
        let root = tempfile::tempdir().expect("home");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))
                .expect("private home");
        }
        let home = Self { root, server };
        home.write("config.toml", config);
        for index in 0..9 {
            home.write(&format!("project/f{index}.txt"), &format!("file {index}\n"));
        }
        home
    }

    /// One that has the list.
    fn listed(server: RouteServer, config: &str) -> Self {
        let home = Self::new(server, config);
        home.write("state/models-dev.json", LIST);
        home
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.root.path().join(name);
        let path = camino::Utf8Path::from_path(&path).expect("utf8");
        rune_core::paths::create_dir_private(path.parent().expect("parent")).expect("directory");
        rune_core::paths::write_private(path, text).expect("written");
    }

    fn command(&self, provider: &str, model: &str, args: &[&str]) -> Command {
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
            .env("RUNE_PROVIDER", provider)
            .env("RUNE_BASE_URL", format!("{}/v1", self.server.address()))
            .env("RUNE_MODEL", model)
            .env("RUNE_API_KEY_ENV", "RUNE_FIXTURE_KEY")
            .env("RUNE_FIXTURE_KEY", "fixture-key")
            .env("RUNE_ALLOW_UNSANDBOXED", "1")
            // Nothing listens there, so only what is on the machine counts.
            .env("RUNE_MODELS_DEV_URL", "http://127.0.0.1:9/api.json")
            .current_dir(root.join("project"))
            .args(args);
        command
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.command("mistral", "m", args).output().expect("rune");
        serde_json::from_slice(&output.stdout).unwrap_or_else(|err| panic!("{err}: {output:?}"))
    }

    /// Types these lines into a session and returns what it showed.
    fn session(&self, lines: &str) -> String {
        let mut child = self
            .command("mistral", "m", &["--accessible"])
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

    fn editor(&self) -> (Editor, Value) {
        let mut editor = Editor::over(self.command("mistral", "m", &["acp"]));
        let session = editor.open(&self.root.path().join("project"));
        (editor, session)
    }

    /// What `rune usage` says the last day cost.
    fn ledger(&self) -> Value {
        self.json(&["usage", "--json"])["total_cost"].clone()
    }

    fn chats(&self) -> usize {
        self.server
            .asked()
            .iter()
            .filter(|asked| asked.path == "/v1/chat/completions")
            .count()
    }
}

fn dollars(micros: u64) -> String {
    rune_net::models_dev::dollars(micros)
}

/// The same amount as a person is shown it.
fn shown_as(dollars: &str) -> String {
    let dollars: f64 = dollars.parse().expect("an amount");
    rune_net::cost::short_dollars((dollars * 1_000_000.0).round() as u64)
}

#[test]
fn each_request_is_priced_by_its_own_size_however_rune_runs() {
    let total = dollars(SHORT * 2 + LONG);

    let ask = Home::listed(reading(2), "");
    let output = ask
        .command("mistral", "m", &["ask", "--jsonl", "go"])
        .output()
        .expect("ask");
    let lines: Vec<Value> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).expect("JSON"))
        .collect();
    let steps: Vec<&Value> = lines
        .iter()
        .filter(|line| line["type"] == "step_finish")
        .map(|line| &line["cost_usd"])
        .collect();
    assert_eq!(steps, [&dollars(SHORT), &dollars(SHORT), &dollars(LONG)]);
    let last = lines.last().expect("the result");
    assert!(last.to_string().contains(&total), "{last}");
    assert_eq!(ask.ledger(), total.as_str());

    let terminal = Home::listed(reading(2), "");
    let shown = terminal.session("go\n/cost\n/quit\n");
    assert!(
        shown.contains(&format!("spent {} this session", shown_as(&total))),
        "{shown}"
    );
    assert_eq!(terminal.ledger(), total.as_str());

    let edited = Home::listed(reading(2), "");
    let (mut editor, session) = edited.editor();
    editor.prompt(3, &session);
    let state = editor.call(4, "_rune/session/state", &json!({"sessionId": session}));
    assert_eq!(state["usage"]["costUsd"], total.as_str(), "{state}");
    drop(editor);
    assert_eq!(edited.ledger(), total.as_str());
}

#[test]
fn a_spending_limit_stops_on_the_higher_price() {
    // Reached by the third request, the long one, and not before the sixth at
    // the ordinary prices.
    let ask = Home::listed(reading(8), "");
    let result = ask.json(&["ask", "--json", "--max-cost", "0.25", "go"]);
    assert_eq!(result["stop_reason"], "spend_limit", "{result}");
    assert_eq!(ask.chats(), 3, "{result}");

    // A terminal session finishes the turn it is in. The next is refused, for
    // which the ordinary prices would be too low.
    let limit = "limits = { session_spend_cents = 25 }";
    let terminal = Home::listed(reading(2), limit);
    let shown = terminal.session("go\nagain\n/quit\n");
    assert!(shown.contains("reaches its $0.25 limit"), "{shown}");
    assert_eq!(terminal.chats(), 3, "{shown}");

    let edited = Home::listed(reading(8), limit);
    let (mut editor, session) = edited.editor();
    let params = json!({"sessionId": session, "prompt": [{"type": "text", "text": "go"}]});
    editor.answer_to(3, "session/prompt", &params);
    assert_eq!(edited.chats(), 3);
}

#[test]
fn helpers_and_subagents_are_priced_by_the_size_of_their_requests() {
    // A child, a reviewer and a question on the side each make one long request.
    // The four of the turn itself are short: it is asked to check its change.
    let home = Home::listed(
        RouteServer::start(|asked| {
            if asked.body.contains("<side_question>") {
                return Reply::chat(&["Aside."], &long());
            }
            if !asked.body.contains("\"tools\"") {
                return Reply::chat(&["clear"], &long());
            }
            if !asked.body.contains("begin the work") {
                return Reply::chat(&["Found."], &long());
            }
            match results(asked) {
                0 => call(
                    0,
                    "subagent",
                    &json!({"action": "run", "task": "CHILD WORK"}),
                    &short(),
                ),
                1 => call(
                    1,
                    "shell",
                    &json!({"action": "run", "command": "echo x >> f0.dat"}),
                    &short(),
                ),
                _ => Reply::chat(&["Answered."], &short()),
            }
        }),
        "review_model = 'm'\npermission_mode = 'auto'\n",
    );
    // One that was there before, so no undo covers the command that changes it.
    home.write("project/f0.dat", "file 0");
    let shown = home.session("begin the work\n/btw what is it?\n/cost\n/quit\n");
    assert_eq!(home.chats(), 7, "{shown}");
    let total = dollars(SHORT * 4 + LONG * 3);
    assert!(
        shown.contains(&format!("spent {} this session", shown_as(&total))),
        "{total}: {shown}"
    );
    assert_eq!(home.ledger(), total.as_str());
}

#[test]
fn a_summary_is_priced_by_the_size_of_each_request_it_took() {
    const SUMMARY: &str = "## Goal\n- go\n## Constraints\n- none\n## Decisions\n- none\n## State\n### Done\n- read\n### In progress\n- none\n### Blocked\n- none\n## Next steps\n- answer\n## Files that matter\n- f1.txt\n## Facts to keep\n- none";
    let is_summary = |asked: &Asked| {
        asked
            .body
            .contains("Reply with text only and call no tools")
    };
    // The first reply is no summary, so it is asked for again. Together two
    // short requests are over the size and neither is.
    for (usage, each) in [(short(), SHORT), (long(), LONG)] {
        let little = json!({"prompt_tokens": 1_000, "completion_tokens": 0});
        let home = Home::listed(
            RouteServer::start(move |asked| {
                if is_summary(asked) {
                    let again = asked.body.contains("NOT A SUMMARY");
                    let text = if again { SUMMARY } else { "NOT A SUMMARY" };
                    return Reply::chat(&[text], &usage);
                }
                let done = results(asked);
                if done >= 6 || asked.body.contains("conversation-checkpoint") {
                    return Reply::chat(&["Answered."], &little);
                }
                let path = json!({"path": format!("f{done}.txt")});
                call(done, "read_file", &path, &little)
            }),
            // Clearing old results alone does not come below this.
            "[models.mistral]\nid = 'm'\ncontext_window = 20000\n\
             [limits]\ncompaction_trigger_percent = 40\n",
        );
        for index in 0..6 {
            home.write(
                &format!("project/f{index}.txt"),
                &format!("some words of file {index} to read\n").repeat(500),
            );
        }
        let shown = home.session("go\n/cost\n/quit\n");
        let summaries = home.server.asked().iter().filter(|a| is_summary(a)).count();
        assert!(summaries >= 2, "{shown}");
        let others = home.chats() - summaries;
        let total = dollars(summaries as u64 * each + others as u64 * 1_000);
        assert!(
            shown.contains(&format!("spent {} this session", shown_as(&total))),
            "{summaries} of {each} and {others}, {total}: {shown}"
        );
        assert_eq!(home.ledger(), total.as_str());
    }
}

#[test]
fn a_request_priced_later_is_priced_by_its_size_too() {
    let home = Home::new(RouteServer::start(|_| Reply::chat(&["Hi."], &long())), "");
    home.session("hello\n/quit\n");
    assert_eq!(home.ledger(), Value::Null);
    home.write("state/models-dev.json", LIST);
    assert_eq!(home.ledger(), dollars(LONG).as_str());
}

#[test]
fn the_prices_in_the_binary_know_long_prompts() {
    let model = rune_net::providers::lookup("xai")
        .and_then(|provider| provider.default_model)
        .expect("default model");
    let prices = rune_net::models_dev::built_in("xai")
        .and_then(|table| table.get(model))
        .and_then(|limits| limits.prices)
        .expect("built-in price");
    let over = 250_000;
    assert!(prices.input > 0);
    let home = Home::new(
        RouteServer::start(move |_| {
            Reply::chat(
                &["Hi."],
                &json!({"prompt_tokens": over, "completion_tokens": 0}),
            )
        }),
        "",
    );
    let output = home
        .command("xai", model, &["ask", "--json", "go"])
        .output()
        .expect("ask");
    let result: Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|err| panic!("{err}: {output:?}"));
    let ordinary = dollars(prices.input * over / 1_000_000);
    let cost = result["cost_usd"].as_str().expect("cost");
    assert!(
        cost.parse::<f64>().expect("a number") > ordinary.parse::<f64>().expect("a number"),
        "{cost} is the ordinary price"
    );
}

/// A message the provider refuses as too long, also what is left of it when it is cut,
/// is left out, so the conversation goes on: in the terminal, and in a headless run
/// that takes it up.
#[test]
fn a_message_too_long_for_the_model_does_not_end_the_conversation() {
    let home = Home::new(
        RouteServer::start(|asked| {
            if asked.body.contains("a line of the log") {
                let error = json!({"code": "context_length_exceeded",
                    "message": "Your input exceeds the context window of this model."});
                Reply::error(400, &json!({ "error": error }))
            } else if asked.path.ends_with("/chat/completions") {
                let usage = json!({"prompt_tokens": 3_000, "completion_tokens": 5});
                Reply::chat(&["fine"], &usage)
            } else {
                Reply::missing()
            }
        }),
        "",
    );
    let paste = "a line of the log ".repeat(40_000);
    let shown = home.session(&format!(
        "remember seven
{paste}
forget the log
/quit
"
    ));
    assert!(shown.contains("the message was left out"), "{shown}");
    let output = home
        .command("mistral", "m", &["ask", "--resume", "last", "opened again"])
        .output()
        .expect("ask");
    assert!(output.status.success(), "{output:?}");
    let asked = home.server.asked();
    let chats: Vec<&str> = asked
        .iter()
        .filter(|asked| asked.path == "/v1/chat/completions")
        .map(|asked| asked.body.as_str())
        .filter(|body| !body.contains("a line of the log"))
        .collect();
    assert_eq!(chats.len(), 3, "{shown}");
    for (body, text) in chats
        .iter()
        .zip(["remember seven", "forget the log", "opened again"])
    {
        assert!(body.contains("remember seven") && body.contains(text));
    }
}

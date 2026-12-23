//! One conversation through every way of running Rune, compared by what is sent.
//!
//! The hosts share the turn loop and differ in what they hand it. A part one of
//! them lacks shows here as a request that differs from the others', whatever
//! that part is.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

#[path = "support/editor.rs"]
mod editor;
mod support;
use editor::{Editor, rune};

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::{Value, json};

/// Thinks aloud and wants its thinking back, so a host that shapes no request
/// for its model is noticed.
const MODEL: &str = "deepseek-v4.1-flash";

const CONFIG: &str = "effort = 'high'\ntemperature = 0.25\n\
    [[hooks]]\nevent = 'post_tool'\nname = 'after'\ntools = ['read_file']\nargv = [PYTHON, SCRIPT]\n\
    [models.chat_completions]\nid = 'deepseek-v4.1-flash'\nmax_output_tokens = 9000\n";

const HOOK: &str = "print('{\"append\": \"HOOK APPENDED\"}')\n";

const PROMPT: &str = "fix the answer";

fn turns() -> Vec<Turn> {
    let mut look = Turn::call("look", "read_file", r#"{"path":"src/answer.txt"}"#);
    look.reasoning = Some("I should look first.".to_owned());
    let mut change = Turn::call(
        "change",
        "edit_file",
        r#"{"path":"src/answer.txt","old_string":"41","new_string":"42"}"#,
    );
    change.text = Some("It is off by one.".to_owned());
    vec![
        look,
        change,
        Turn::call("missing", "read_file", r#"{"path":"no/such/file.txt"}"#),
        Turn::text("Fixed."),
        Turn::text("Nothing checks it."),
    ]
}

/// A profile and a project, new for each host, at a path of the same length.
struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            root: tempfile::tempdir().expect("temporary directory"),
        };
        fixture.write("project/src/answer.txt", "41\n");
        fixture.write("project/AGENTS.md", "PROJECT RULE: be brief.\n");
        fixture.write("project/src/AGENTS.md", "FOLDER RULE: numbers only.\n");
        fixture.write("after.py", HOOK);
        let config = CONFIG
            .replace("PYTHON", &json!(support::python()).to_string())
            .replace(
                "SCRIPT",
                &json!(fixture.root.path().join("after.py")).to_string(),
            );
        fixture.write("config.toml", &config);
        fixture
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.root.path().join(name);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("folder");
        std::fs::write(path, text).expect("file");
    }

    fn project(&self) -> PathBuf {
        self.root.path().join("project")
    }
}

/// Requests as every host is expected to send them: without the name of the
/// temporary folder and what only one of them can have.
fn sent(provider: &ScriptedProvider, fixture: &Fixture) -> Vec<Value> {
    let folder = fixture.root.path();
    let resolved = folder.canonicalize().expect("the folder");
    let names = [folder, &resolved].map(|path: &Path| {
        // As JSON holds it.
        let quoted = json!(path).to_string();
        quoted.trim_matches('"').to_owned()
    });
    provider
        .requests()
        .iter()
        .map(|request| {
            let mut text = request.body.clone();
            for name in names.iter().rev() {
                text = text.replace(name, "ROOT");
            }
            let mut body: Value = serde_json::from_str(&text).expect("request body");
            let fields = body.as_object_mut().expect("an object");
            // Made from the instructions and the tools, which are compared.
            fields.remove("prompt_cache_key");
            body
        })
        .collect()
}

fn in_ask() -> (Vec<Value>, Fixture) {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::start(turns());
    let output = rune(fixture.root.path(), &provider.base_url())
        .env("RUNE_MODEL", MODEL)
        .current_dir(fixture.project())
        .args(["ask", PROMPT])
        .output()
        .expect("rune runs");
    assert!(output.status.success(), "{output:?}");
    (sent(&provider, &fixture), fixture)
}

/// The session of the terminal, with whole lines for keys: its turns are run by
/// the same code.
fn in_the_terminal() -> (Vec<Value>, Fixture) {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::start(turns());
    let mut child = rune(fixture.root.path(), &provider.base_url())
        .env("RUNE_MODEL", MODEL)
        .current_dir(fixture.project())
        .arg("--accessible")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("rune runs");
    child
        .stdin
        .take()
        .expect("input")
        .write_all(format!("{PROMPT}\n/quit\n").as_bytes())
        .expect("typed");
    let output = child.wait_with_output().expect("output");
    assert!(output.status.success(), "{output:?}");
    (sent(&provider, &fixture), fixture)
}

fn in_an_editor() -> (Vec<Value>, Fixture) {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::start(turns());
    let mut command = rune(fixture.root.path(), &provider.base_url());
    command.env("RUNE_MODEL", MODEL).arg("acp");
    let mut editor = Editor::over(command);
    let session = editor.open(&fixture.project());
    editor.say(3, &session, PROMPT);
    drop(editor);
    (sent(&provider, &fixture), fixture)
}

/// The parts of a request that say how the model is to answer.
fn shape(body: &Value) -> Value {
    let mut shape = body.clone();
    let fields = shape.as_object_mut().expect("an object");
    fields.remove("messages");
    fields.remove("tools");
    shape
}

/// The names of the tools a request offers.
fn tools(body: &Value) -> Vec<String> {
    body["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .map(|tool| tool["function"]["name"].as_str().expect("name").to_owned())
        .collect()
}

fn messages(body: &Value) -> &Vec<Value> {
    body["messages"].as_array().expect("messages")
}

#[test]
fn an_editor_sends_what_the_terminal_sends() {
    let (terminal, _first) = in_the_terminal();
    let (editor, _second) = in_an_editor();
    assert_eq!(editor.len(), terminal.len());
    for (step, (editor, terminal)) in editor.iter().zip(&terminal).enumerate() {
        assert_eq!(shape(editor), shape(terminal), "request {step}");
        // The protocol has no way to put a question of the model to the user.
        let mut expected = terminal["tools"].clone();
        expected
            .as_array_mut()
            .expect("tools")
            .retain(|tool| tool["function"]["name"] != "ask_user_question");
        assert_eq!(editor["tools"], expected, "request {step}");
        assert_eq!(messages(editor), messages(terminal), "request {step}");
    }
    // What the comparison rests on was there to compare.
    let last = messages(terminal.last().expect("a request"));
    let all = json!(last).to_string();
    for part in ["PROJECT RULE", "FOLDER RULE", "HOOK APPENDED"] {
        assert!(all.contains(part), "{part}: {all}");
    }
}

#[test]
fn a_headless_run_differs_from_the_terminal_only_in_what_nobody_can_answer() {
    let (terminal, _first) = in_the_terminal();
    let (ask, _second) = in_ask();
    assert_eq!(ask.len(), terminal.len());
    for (step, (ask, terminal)) in ask.iter().zip(&terminal).enumerate() {
        assert_eq!(shape(ask), shape(terminal), "request {step}");
        let mut expected = tools(terminal);
        expected.retain(|name| !["ask_user_question", "install_skill"].contains(&name.as_str()));
        assert_eq!(tools(ask), expected, "request {step}");
        // The first message is the prompt, with a note on running alone in `ask`.
        assert_eq!(
            messages(ask)[2..],
            messages(terminal)[2..],
            "request {step}"
        );
        let prompt = &messages(ask)[1]["content"].to_string();
        assert!(prompt.contains(PROMPT), "{prompt}");
    }
}

/// The SDK has the embedder's tools and instructions, so only the form of its
/// requests can be compared: how the model is asked and what it is given back.
#[test]
fn the_sdk_shapes_its_requests_as_the_other_hosts_do() {
    use rune_sdk::agent::{Agent, AgentOptions, Dialect, HostTool, HostToolResult, PromptOptions};

    let (terminal, _fixture) = in_the_terminal();
    let provider = ScriptedProvider::start(vec![
        turns().remove(0),
        turns().remove(1),
        Turn::text("Fixed."),
        Turn::text("Nothing checks it."),
    ]);
    let tool = |name: &str| {
        HostTool::new(
            name,
            "A tool of the program.",
            json!({"type": "object", "properties": {}}),
            |_, _| Ok(HostToolResult::text("done")),
        )
    };
    let mut agent = Agent::new(AgentOptions {
        api_key: "fixture-key".to_owned(),
        model: Some(MODEL.to_owned()),
        instructions: Some(vec!["You are a test assistant.".to_owned()]),
        tools: vec![tool("read_file"), tool("edit_file")],
        base_url: provider.base_url(),
        dialect: Dialect::ChatCompletions,
        fetch: None,
        auto_compact: true,
        context_window: None,
    })
    .expect("an agent")
    .with_effort(rune_core::config::Effort::High)
    .with_temperature(0.25)
    .with_max_output_tokens(9_000);
    let mut turn = agent
        .prompt(PROMPT, PromptOptions::default())
        .expect("a turn");
    turn.result().expect("the turn ends");
    let requests: Vec<Value> = provider
        .requests()
        .iter()
        .map(|request| {
            let mut body: Value = serde_json::from_str(&request.body).expect("request body");
            body.as_object_mut()
                .expect("an object")
                .remove("prompt_cache_key");
            body
        })
        .collect();
    // The two conversations are the same until the third answer.
    assert!(requests.len() >= 3);
    for (step, (sdk, terminal)) in requests.iter().zip(&terminal).take(3).enumerate() {
        assert_eq!(shape(sdk), shape(terminal), "request {step}");
        // Everything the model itself said goes back to it in the same form.
        let said = |body: &Value| -> Vec<Value> {
            messages(body)
                .iter()
                .filter(|message| message["role"] == "assistant")
                .cloned()
                .collect()
        };
        assert_eq!(said(sdk), said(terminal), "request {step}");
    }
}

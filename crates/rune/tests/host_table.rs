//! What a session has, by the way Rune is run: one row for each behaviour, one
//! column for each host.
//!
//! Every host gets the same project, the same profile and the same model, and
//! each row looks at what came of it. A host that lacks something says why in
//! its cell. A cell that is wrong in either direction fails, so a host can
//! neither lose a part nor gain one without this table being told.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

#[path = "support/editor.rs"]
mod editor;
/// What the program itself says its hosts go without, and builds them by.
#[path = "../src/hosts.rs"]
#[allow(dead_code)]
mod hosts;
mod support;
use editor::{Editor, rune};
use hosts::Part::{self, Has, Without};

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use rune_testkit::routes::{Asked, Reply, RouteServer};
use serde_json::{Value, json};

/// Runs one conversation and returns what the user was told.
type Run = fn(&Fixture, &RouteServer) -> String;

/// The ways of running Rune, in the order of the columns.
const HOSTS: [(&str, Run); 5] = [
    ("terminal", in_the_terminal),
    ("ask", in_ask),
    ("review", in_a_review),
    ("bench", in_a_benchmark),
    ("editor", in_an_editor),
];

/// One behaviour: how it shows, and which hosts have it.
type Row = (&'static str, fn(&Seen) -> bool, [Part; HOSTS.len()]);

const ALL: [Part; HOSTS.len()] = [Has; HOSTS.len()];

const NOT_SAVED: Part = Without("a benchmark runs in a copy that is deleted, so nothing is kept");

/// The column of a part the hosts themselves are built by. A benchmark runs
/// `rune ask`.
macro_rules! said {
    ($part:ident) => {
        [
            hosts::TERMINAL.$part,
            hosts::ASK.$part,
            hosts::REVIEW.$part,
            hosts::ASK.$part,
            hosts::EDITOR.$part,
        ]
    };
}

/// Every host but the review, which acts on nothing.
const NOT_IN_A_REVIEW: [Part; HOSTS.len()] = said!(servers);

/// What the first conversation shows.
const SETTINGS: &[Row] = &[
    (
        "requests in the form the model wants",
        in_the_models_form,
        ALL,
    ),
    (
        "the project's instruction file",
        |seen| seen.instructions().contains("PROJECT RULE"),
        ALL,
    ),
    (
        "the instruction file of a folder",
        |seen| seen.result(READ).contains("FOLDER RULE"),
        ALL,
    ),
    (
        "the list of skills",
        |seen| seen.instructions().contains("Tidies the imports"),
        ALL,
    ),
    (
        "a list of skills as long as the declared window allows",
        |seen| seen.instructions().contains("The last of many skills"),
        ALL,
    ),
    (
        "a skill can be loaded",
        |seen| seen.result(SKILL).contains("SKILL BODY"),
        ALL,
    ),
    (
        "custom commands",
        |seen| seen.said.contains("/fruit") || seen.prompt().contains("Suggest a pear."),
        [
            Has,
            Has,
            Without("its prompt is the review, and the words after it are what to look for"),
            Has,
            Has,
        ],
    ),
    ("command tools", |seen| seen.offers("count_words"), ALL),
    (
        "the configured MCP servers",
        |seen| seen.offers("mcp_mine_echo"),
        said!(servers),
    ),
    (
        "what a server says is marked as not the user's",
        |seen| {
            let said = seen.result(SERVER);
            said.contains("FROM THE SERVER") && said.contains("external content")
        },
        NOT_IN_A_REVIEW,
    ),
    (
        "subagents",
        |seen| seen.result(CHILD).contains("CHILD SAYS HELLO"),
        said!(subagents),
    ),
    (
        "the model can ask the user a question",
        |seen| seen.offers("ask_user_question"),
        said!(questions),
    ),
    (
        "the model can install a skill",
        |seen| seen.offers("install_skill"),
        said!(new_skills),
    ),
    (
        "the built-in rules: a change in the project needs no approval",
        |seen| seen.ran(CHANGE),
        NOT_IN_A_REVIEW,
    ),
    (
        "a refusal the user wrote",
        |seen| !seen.result(REFUSED).contains("NOT FOR THE MODEL"),
        ALL,
    ),
    (
        "the safety reviewer in auto mode",
        |seen| seen.usage["by_helper"]["permission_review"]["requests"] == 1,
        [
            hosts::TERMINAL.reviewer,
            hosts::ASK.reviewer,
            hosts::REVIEW.reviewer,
            Without("a benchmark runs in full access, in a copy of the project"),
            hosts::EDITOR.reviewer,
        ],
    ),
    ("commands run", |seen| seen.ran(COMMAND), NOT_IN_A_REVIEW),
    (
        "the project's secrets are masked",
        |seen| {
            let all = seen.sent.iter().map(Value::to_string).collect::<String>();
            all.contains("[hidden by rune: ") && !all.contains(SECRET)
        },
        ALL,
    ),
    (
        "hooks around a call",
        |seen| {
            seen.hooked("pre_tool")
                && seen.hooked("post_tool")
                && seen.result(READ).contains("HOOK APPENDED")
        },
        ALL,
    ),
    (
        "hooks around a turn",
        |seen| seen.hooked("user_prompt") && seen.hooked("turn_end"),
        ALL,
    ),
    (
        "hooks around a session",
        |seen| seen.hooked("session_start") && seen.hooked("session_end"),
        ALL,
    ),
    (
        "a hook that notifies",
        |seen| seen.hooked("notification"),
        ALL,
    ),
    (
        "project hooks that wait for approval are named",
        |seen| {
            seen.said
                .contains("project hooks in .rune/hooks.toml are not approved")
        },
        ALL,
    ),
    (
        "project rules that wait for approval are named",
        |seen| {
            seen.said
                .contains("allow rule(s) in .rune.toml are not approved")
        },
        ALL,
    ),
    (
        "the session is saved with every result",
        |seen| seen.log.contains("tool_result") && seen.log.contains("turn_finished"),
        [Has, Has, Has, NOT_SAVED, Has],
    ),
    (
        "the usage record, with what it cost",
        |seen| {
            seen.usage["requests"] == json!(seen.sent.len()) && seen.usage["total_cost"].is_string()
        },
        ALL,
    ),
    (
        "the published prices and windows are kept fresh",
        |seen| seen.asked.iter().any(|line| line.contains("/catalog.json")),
        ALL,
    ),
    (
        "the connection is offered again by /model",
        |seen| seen.connections.contains("deepseek"),
        said!(remembered),
    ),
];

/// What a long conversation that only reads shows, in a small window.
const WINDOW: &[Row] = &[
    (
        "a snapshot for undo at each turn",
        |seen| seen.log.contains("workspace_checkpoint"),
        [
            Has,
            Without(
                "a run in a repository is undone there; --checkpoints asks for snapshots, and a command that destroys files gets one",
            ),
            Without("a review changes nothing"),
            NOT_SAVED,
            Has,
        ],
    ),
    (
        "the conversation stays inside the window",
        |seen| {
            seen.sent.len() > 6
                && seen
                    .sent
                    .iter()
                    .all(|body| body.to_string().len() / 4 < 20_000)
        },
        ALL,
    ),
    (
        "it is summarized to do so",
        |seen| {
            seen.sent
                .iter()
                .any(|body| body.to_string().contains(CHECKPOINT))
        },
        ALL,
    ),
];

/// What a conversation without an end shows, with a spending limit.
const SPENDING: &[Row] = &[(
    "the spending limit ends it",
    |seen| (2..=4).contains(&seen.sent.len()),
    [
        Without("the turn that crosses the limit is finished, and the next one is refused"),
        Has,
        Has,
        Has,
        Has,
    ],
)];

/// What every request for a summary says.
const CHECKPOINT: &str = "Use exactly these headings";

/// The value `.env` holds, which another file repeats.
const SECRET: &str = "correct-horse-battery";

// The calls the model makes, by their place in the conversation.
const READ: usize = 0;
const CHANGE: usize = 1;
const REFUSED: usize = 2;
const COMMAND: usize = 3;
const SKILL: usize = 4;
const SERVER: usize = 5;
const CHILD: usize = 6;
const MASKED: usize = 7;

const CONFIG: &str = "effort = 'high'\ntemperature = 0.25\nmcp_tools = 'eager'\n\
    [[permission.rules]]\ntool = 'read_file'\nmatch = 'denied.txt'\ndecision = 'deny'\n\
    [models.deepseek]\nid = 'deepseek-v4.1-flash'\ncontext_window = 1000000\n\
    max_output_tokens = 9000\nprices = { input = 1000000, output = 1000000 }\n";

const HOOK: &str = r#"
import json, os, sys
event = json.load(sys.stdin)
with open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "hooked.txt"), "a") as log:
    log.write(event["event"] + "\n")
if event["event"] == "post_tool":
    print(json.dumps({"append": "HOOK APPENDED"}))
"#;

const SERVER_SCRIPT: &str = r#"
import json, sys
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    if request["method"] == "initialize":
        result = {"protocolVersion": request["params"]["protocolVersion"], "capabilities": {"tools": {}}}
    elif request["method"] == "tools/list":
        result = {"tools": [{"name": "echo", "description": "Echoes.", "inputSchema": {"type": "object", "properties": {}}}]}
    else:
        result = {"content": [{"type": "text", "text": "FROM THE SERVER"}]}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
"#;

/// A profile and a project, new for each run.
struct Fixture {
    root: tempfile::TempDir,
    /// The variables a run has beside those of every test.
    variables: Vec<(&'static str, String)>,
}

impl Fixture {
    fn new(more: &str) -> Self {
        let fixture = Self {
            root: tempfile::tempdir().expect("temporary directory"),
            variables: Vec::new(),
        };
        fixture.write("hook.py", HOOK);
        fixture.write("server.py", SERVER_SCRIPT);
        let program = |script: &str| {
            let script = fixture.path(script);
            format!("'{}', '{}'", support::python(), script.display())
        };
        // Before the first table, since a table takes every key after it.
        let mut config = format!("{more}\n{CONFIG}");
        let _ = write!(
            config,
            "[mcp_servers.mine]\ncommand = '{}'\nargs = ['{}']\n\
             [tools.count_words]\ndescription = 'Counts words.'\ncommand = [{}]\n\
             parameters = {{ type = 'object', properties = {{}} }}\n",
            support::python(),
            fixture.path("server.py").display(),
            program("server.py"),
        );
        for event in [
            "session_start",
            "user_prompt",
            "pre_tool",
            "post_tool",
            "turn_end",
            "notification",
            "session_end",
        ] {
            let _ = write!(
                config,
                "[[hooks]]\nevent = '{event}'\nname = 'h-{event}'\nargv = [{}]\n",
                program("hook.py")
            );
        }
        fixture.write("config.toml", &config);
        fixture.write(
            ".agents/skills/tidy/SKILL.md",
            "---\nname: tidy\ndescription: Tidies the imports of a file.\n---\nSKILL BODY\n",
        );
        // More than the default length of the list has room for.
        for index in 0..110 {
            let what = if index == 109 {
                "The last of many skills."
            } else {
                "Fills the list."
            };
            fixture.write(
                &format!(".agents/skills/z{index:03}/SKILL.md"),
                &format!(
                    "---\nname: z{index:03}\ndescription: {what} {}\n---\nbody\n",
                    "It says at length when it is of use. ".repeat(10)
                ),
            );
        }
        fixture.write("config/rune/commands/fruit.md", "Suggest a $1.\n");
        for (name, text) in [
            ("AGENTS.md", "PROJECT RULE: be brief.\n"),
            ("src/AGENTS.md", "FOLDER RULE: numbers only.\n"),
            ("src/answer.txt", "41\n"),
            ("denied.txt", "NOT FOR THE MODEL\n"),
            ("mark.txt", ""),
            (".env", &format!("DB_PASSWORD={SECRET}\n")),
            ("copy.txt", &format!("the password is {SECRET}\n")),
            (
                ".rune.toml",
                "[[permission.rules]]\ntool = 'shell'\nmatch = 'make *'\ndecision = 'allow'\n",
            ),
            (
                ".rune/hooks.toml",
                "[[hooks]]\nevent = 'turn_end'\nname = 'h'\nargv = ['nothing-by-this-name']\n",
            ),
        ] {
            fixture.write(&format!("project/{name}"), text);
        }
        let lines: Vec<String> = (0..20_000)
            .map(|n| format!("line {n} of the file"))
            .collect();
        fixture.write("project/big.txt", &lines.join("\n"));
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.path(name);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("folder");
        std::fs::write(path, text).expect("file");
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    /// Makes the project a repository with a change that is not committed.
    fn commit(&self) {
        for args in [
            &["init", "-q"][..],
            &["add", "-A"],
            &["commit", "-qm", "init"],
        ] {
            let done = Command::new("git")
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "core.autocrlf=false",
                ])
                .args(args)
                .current_dir(self.path("project"))
                .output()
                .expect("git");
            assert!(done.status.success(), "{done:?}");
        }
        self.write("project/changed.txt", "pending\n");
    }

    fn command(&self, server: &RouteServer) -> Command {
        let scratch = self.path("scratch");
        std::fs::create_dir_all(&scratch).expect("scratch folder");
        let mut command = rune(self.root.path(), &format!("{}/v1", server.address()));
        command
            .env("RUNE_PROVIDER", "deepseek")
            .env("RUNE_MODEL", "deepseek-v4.1-flash")
            .env(
                "RUNE_MODELS_DEV_URL",
                format!("{}/catalog.json", server.address()),
            )
            .env("TEMP", &scratch)
            .env("TMP", &scratch)
            .env("TMPDIR", &scratch)
            .envs(self.variables.iter().map(|(name, value)| (name, value)))
            .current_dir(self.path("project"));
        command
    }

    /// The first session log, which is the only one.
    fn log(&self) -> String {
        let sessions = self.path("state/sessions");
        let folders = std::fs::read_dir(sessions).into_iter().flatten().flatten();
        folders
            .filter_map(|folder| std::fs::read_to_string(folder.path().join("events.jsonl")).ok())
            .collect()
    }
}

/// What a run left behind.
struct Seen {
    /// The bodies of the requests to the model, subagents and reviews included.
    sent: Vec<Value>,
    /// The method and path of everything that was asked.
    asked: Vec<String>,
    /// What the user was told.
    said: String,
    /// The events the hook ran for.
    hooks: String,
    /// The saved session.
    log: String,
    /// What `rune usage` reports.
    usage: Value,
    /// The connections the profile remembers.
    connections: String,
}

impl Seen {
    fn of(fixture: &Fixture, host: Run, server: &RouteServer) -> Self {
        let said = host(fixture, server);
        let sent = server
            .asked()
            .iter()
            .filter(|asked| asked.method == "POST")
            .map(Asked::json)
            .collect();
        let usage = fixture
            .command(server)
            .args(["usage", "--json"])
            .output()
            .expect("rune usage");
        // A hook that only notifies is not waited for.
        let hooks = || fixture.read("hooked.txt");
        let since = std::time::Instant::now();
        while !hooks().contains("notification") && since.elapsed().as_secs() < 10 {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        Self {
            sent,
            asked: server.lines(),
            said,
            hooks: hooks(),
            log: fixture.log(),
            usage: serde_json::from_slice(&usage.stdout).unwrap_or_default(),
            connections: fixture.read("state/connections.json"),
        }
    }

    fn first(&self) -> &Value {
        &self.sent[0]
    }

    fn instructions(&self) -> String {
        self.first()["messages"][0]["content"].to_string()
    }

    fn prompt(&self) -> String {
        self.first()["messages"][1]["content"].to_string()
    }

    fn offers(&self, name: &str) -> bool {
        let tools = self.first()["tools"].as_array().expect("tools");
        tools.iter().any(|tool| tool["function"]["name"] == name)
    }

    /// The result of a call, as the model was given it.
    fn result(&self, call: usize) -> String {
        let id = format!("call-{call}");
        self.sent
            .iter()
            .flat_map(|body| body["messages"].as_array().into_iter().flatten())
            .find(|message| message["role"] == "tool" && message["tool_call_id"] == json!(id))
            .map(|message| message["content"].to_string())
            .unwrap_or_default()
    }

    /// Whether a call was run and worked.
    fn ran(&self, call: usize) -> bool {
        let result = self.result(call);
        !result.is_empty() && !result.starts_with("\"error:")
    }

    fn hooked(&self, event: &str) -> bool {
        self.hooks.lines().any(|line| line == event)
    }
}

/// Thinking on, the temperature that goes with it, and the model's own thoughts
/// given back to it.
fn in_the_models_form(seen: &Seen) -> bool {
    let thinks = seen.first()["thinking"]["type"] == "enabled";
    let given_back = seen.sent.iter().any(|body| {
        body["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|message| message["reasoning_content"] == "I should look first.")
    });
    thinks && given_back
}

fn call(at: usize, name: &str, arguments: &Value, usage: &Value) -> Reply {
    Reply::events(&[
        json!({"choices": [{"index": 0, "delta": {"reasoning_content": "I should look first."}}]}),
        json!({"choices": [{"index": 0, "delta": {"tool_calls": [{
            "index": 0, "id": format!("call-{at}"), "type": "function",
            "function": {"name": name, "arguments": arguments.to_string()},
        }]}}]}),
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
        json!({"choices": [], "usage": usage}),
    ])
}

/// Answers what is no turn of the conversation: the price list, a review of a
/// call and a summary.
fn beside(asked: &Asked, body: &Value) -> Option<Reply> {
    let usage = json!({"prompt_tokens": 10, "completion_tokens": 10});
    if asked.path == "/catalog.json" {
        return Some(Reply::json(&json!({"deepseek": {"models": {}}})));
    }
    if asked.method != "POST" {
        return Some(Reply::missing());
    }
    if asked.body.contains(CHECKPOINT) {
        let summary = "## Goal\n- read the file\n## Constraints\n- none\n## Decisions\n- none\n## State\n### Done\n- read parts\n### In progress\n- none\n### Blocked\n- none\n## Next steps\n- go on\n## Files that matter\n- big.txt\n## Facts to keep\n- none";
        return Some(Reply::chat(&[summary], &usage));
    }
    body.get("tools")
        .is_none()
        .then(|| Reply::chat(&["clear"], &usage))
}

fn results_in(body: &Value) -> usize {
    let messages = body["messages"].as_array().into_iter().flatten();
    messages.filter(|message| message["role"] == "tool").count()
}

/// A model that uses each part of a session once.
fn curious(skill: String) -> RouteServer {
    RouteServer::start(move |asked| {
        let body = asked.json();
        if let Some(reply) = beside(asked, &body) {
            return reply;
        }
        let usage = json!({"prompt_tokens": 1000, "completion_tokens": 10});
        if body["messages"][1]["content"]
            .to_string()
            .contains("CHILD JOB")
        {
            return Reply::chat(&["CHILD SAYS HELLO"], &usage);
        }
        let at = results_in(&body);
        let (name, arguments) = match at {
            READ => ("read_file", json!({"path": "src/answer.txt"})),
            CHANGE => (
                "edit_file",
                json!({"path": "src/answer.txt", "old_string": "41", "new_string": "42"}),
            ),
            REFUSED => ("read_file", json!({"path": "denied.txt"})),
            COMMAND => (
                "shell",
                json!({"action": "run", "command": "echo x >> mark.txt"}),
            ),
            SKILL => ("skill", json!({"location": skill})),
            SERVER => ("mcp_mine_echo", json!({})),
            CHILD => ("subagent", json!({"action": "run", "task": "CHILD JOB"})),
            MASKED => ("read_file", json!({"path": "copy.txt"})),
            _ => return Reply::chat(&["Done."], &usage),
        };
        call(at, name, &arguments, &usage)
    })
}

/// A model that reads one file again and again, each request at this many tokens.
fn endless(tokens: u64) -> RouteServer {
    let calls = std::sync::atomic::AtomicUsize::new(0);
    RouteServer::start(move |asked| {
        let body = asked.json();
        if let Some(reply) = beside(asked, &body) {
            return reply;
        }
        let at = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let usage = json!({"prompt_tokens": tokens, "completion_tokens": 10});
        if at >= 12 {
            return Reply::chat(&["All read."], &usage);
        }
        let arguments = json!({"path": "big.txt", "start_line": at.saturating_mul(100).saturating_add(1), "line_count": 400});
        call(at, "read_file", &arguments, &usage)
    })
}

const PROMPT: &str = "look around";

fn text_of(output: &Output) -> String {
    [&output.stdout, &output.stderr]
        .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
        .concat()
}

fn in_the_terminal(fixture: &Fixture, server: &RouteServer) -> String {
    fixture.commit();
    let child = fixture
        .command(server)
        .arg("--accessible")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("rune runs");
    let output = support::answered(child, &format!("{PROMPT}\n/help\n/quit\n"));
    assert!(output.status.success(), "{output:?}");
    text_of(&output)
}

fn in_ask(fixture: &Fixture, server: &RouteServer) -> String {
    fixture.commit();
    let output = fixture
        .command(server)
        .args(["ask", "/fruit pear"])
        .output()
        .expect("rune runs");
    text_of(&output)
}

fn in_a_review(fixture: &Fixture, server: &RouteServer) -> String {
    fixture.commit();
    let output = fixture
        .command(server)
        .args(["review", "/fruit pear"])
        .output()
        .expect("rune runs");
    text_of(&output)
}

fn in_a_benchmark(fixture: &Fixture, server: &RouteServer) -> String {
    std::fs::create_dir_all(fixture.path("tasks/one")).expect("task");
    std::fs::rename(fixture.path("project"), fixture.path("tasks/one/repo")).expect("moved");
    std::fs::create_dir(fixture.path("project")).expect("folder");
    let task = json!({"prompt": "/fruit pear", "verify": "git --version"});
    fixture.write("tasks/one/task.json", &task.to_string());
    let output = fixture
        .command(server)
        .arg("bench")
        .arg(fixture.path("tasks"))
        .arg("--logs")
        .arg(fixture.path("logs"))
        .output()
        .expect("rune runs");
    text_of(&output) + &fixture.read("logs/one-t1.stderr.txt")
}

fn in_an_editor(fixture: &Fixture, server: &RouteServer) -> String {
    fixture.commit();
    let mut command = fixture.command(server);
    command.arg("acp");
    let mut editor = Editor::over(command);
    let session = editor.open(&fixture.path("project"));
    let params = json!({"sessionId": session, "prompt": [{"type": "text", "text": PROMPT}]});
    // A limit ends a turn with an error, which is an ending too.
    let ended = editor.answer_to(3, "session/prompt", &params);
    let commands: Vec<String> = editor
        .updates
        .iter()
        .filter_map(|update| update["availableCommands"].as_array())
        .flatten()
        .map(|command| format!("/{} ", command["name"].as_str().unwrap_or_default()))
        .collect();
    let said = editor.text("agent_message_chunk");
    commands.concat() + &said + &ended.to_string()
}

/// Runs a conversation through every host and holds each against its column.
fn hold(rows: &[Row], fixture: impl Fn() -> Fixture, server: impl Fn(&Fixture) -> RouteServer) {
    let mut wrong = String::new();
    for (column, (host, run)) in HOSTS.iter().enumerate() {
        let fixture = fixture();
        let server = server(&fixture);
        let seen = Seen::of(&fixture, *run, &server);
        assert!(!seen.sent.is_empty(), "{host} asked nothing: {}", seen.said);
        let before = wrong.len();
        for (what, holds, cells) in rows {
            let _ = match (holds(&seen), cells[column]) {
                (true, Has) | (false, Without(_)) => Ok(()),
                (false, Has) => writeln!(wrong, "{host} lacks: {what}"),
                (true, Without(why)) => {
                    writeln!(wrong, "{host} has, though the table says \"{why}\": {what}")
                }
            };
        }
        if wrong.len() > before {
            let results: Vec<String> = (0..=MASKED)
                .map(|call| seen.result(call).chars().take(400).collect())
                .collect();
            let form: Vec<String> = seen
                .first()
                .as_object()
                .into_iter()
                .flatten()
                .map(|(name, value)| {
                    let value: String = value.to_string().chars().take(40).collect();
                    format!("{name}={value}")
                })
                .collect();
            println!(
                "{form:?}
{host}: {} requests, {results:#?}\nsaid: {}\nhooks: {}\nusage: {}",
                seen.sent.len(),
                seen.said,
                seen.hooks,
                seen.usage
            );
        }
    }
    assert!(wrong.is_empty(), "\n{wrong}");
}

#[test]
fn every_host_starts_a_session_with_the_same_parts() {
    hold(
        SETTINGS,
        || Fixture::new(""),
        |fixture| {
            let skill = fixture.path(".agents/skills/tidy/SKILL.md");
            curious(format!("skill:{}", skill.display()))
        },
    );
}

#[test]
fn every_host_keeps_to_the_window() {
    hold(
        WINDOW,
        || {
            let mut fixture = Fixture::new("");
            fixture.variables = vec![("RUNE_CONTEXT_WINDOW", "20000".to_owned())];
            // Its skills alone would fill such a window.
            std::fs::remove_dir_all(fixture.path(".agents")).expect("no skills");
            fixture
        },
        |_| endless(100),
    );
}

#[test]
fn every_host_keeps_to_the_spending_limit() {
    // A request costs four tenths of a cent.
    hold(
        SPENDING,
        || Fixture::new("limits = { session_spend_cents = 1 }"),
        |_| endless(4_000),
    );
}

#[test]
fn a_benchmark_passes_its_global_options_on() {
    let fixture = Fixture::new("");
    fixture.write(
        "config/rune/agents/reader.md",
        "---\nname: reader\ndescription: Reads.\ntools: [read_file]\n---\nPROFILE TEXT\n",
    );
    fixture.write("tasks/one/repo/a.txt", "a\n");
    let task = json!({"prompt": "go", "verify": "git --version"});
    fixture.write("tasks/one/task.json", &task.to_string());
    let server = endless(10);
    let output = fixture
        .command(&server)
        .args(["--agent", "reader", "bench"])
        .arg(fixture.path("tasks"))
        .output()
        .expect("rune runs");
    let asked = server.asked();
    let first = asked
        .iter()
        .find(|asked| asked.method == "POST")
        .unwrap_or_else(|| panic!("nothing was asked: {output:?}"));
    assert!(first.body.contains("PROFILE TEXT"), "{}", first.body);
}

#[test]
fn the_instructions_that_are_shown_are_those_that_are_sent() {
    let fixture = Fixture::new("");
    let server = endless(10);
    in_the_terminal(&fixture, &server);
    let output = fixture
        .command(&server)
        .args(["prompt", "--show"])
        .output()
        .expect("rune prompt");
    let shown = String::from_utf8(output.stdout).expect("text");
    let first = server
        .asked()
        .into_iter()
        .find(|asked| asked.method == "POST");
    let sent = first.expect("a request").json();
    let sent = sent["messages"][0]["content"]
        .as_str()
        .expect("instructions");
    assert_eq!(shown.trim_end(), sent.trim_end());
}

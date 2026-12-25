//! An editor session has what a session in the terminal has in that folder.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

#[path = "support/editor.rs"]
mod editor;
mod support;
use editor::{Editor, rune};

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::{Value, json};

/// A profile with a project in it.
struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("temporary directory");
        std::fs::create_dir(root.path().join("project")).expect("project");
        Self { root }
    }

    fn root(&self) -> &Path {
        self.root.path()
    }

    fn project(&self) -> PathBuf {
        self.root.path().join("project")
    }

    /// Writes a file under the profile's folder.
    fn write(&self, name: &str, text: &str) {
        let path = self.root.path().join(name);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("folder");
        std::fs::write(path, text).expect("file");
    }

    /// Runs `rune` in the project with this profile.
    fn run(&self, provider: &ScriptedProvider, args: &[&str]) -> String {
        let output = rune(self.root(), &provider.base_url())
            .current_dir(self.project())
            .args(args)
            .output()
            .expect("rune runs");
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).expect("text")
    }
}

fn body(provider: &ScriptedProvider, index: usize) -> Value {
    serde_json::from_str(&provider.requests()[index].body).expect("request body")
}

fn tool_names(body: &Value) -> Vec<String> {
    body["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .map(|tool| tool["function"]["name"].as_str().expect("name").to_owned())
        .collect()
}

/// The newest tool result the model was sent.
fn last_result(provider: &ScriptedProvider) -> String {
    let requests = provider.requests();
    let body: Value =
        serde_json::from_str(&requests.last().expect("a request").body).expect("request body");
    body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .rev()
        .find(|message| message["role"] == "tool")
        .map(|message| message["content"].to_string())
        .expect("a result")
}

const SKILL: &str =
    "---\nname: tidy\ndescription: Tidies the imports of a file.\n---\nSKILL BODY: sort them.\n";

#[test]
fn an_editor_session_is_offered_the_tools_of_the_terminal() {
    let fixture = Fixture::new();
    fixture.write("project/.agents/skills/tidy/SKILL.md", SKILL);
    fixture.write("project/a.txt", "text a\n");
    let skill = fixture.project().join(".agents/skills/tidy/SKILL.md");
    let location = format!("skill:{}", skill.display());
    let provider = ScriptedProvider::start(vec![
        Turn::call("load", "skill", &json!({"location": location}).to_string()),
        Turn::call(
            "delegate",
            "subagent",
            r#"{"action":"run","task":"Read a.txt."}"#,
        ),
        // The child's two requests.
        Turn::call("read", "read_file", r#"{"path":"a.txt"}"#),
        Turn::text("CHILD: it says text a."),
        Turn::text("done"),
    ]);
    let mut editor = Editor::start(fixture.root(), &provider, "");
    let session = editor.open(&fixture.project());
    editor.prompt(3, &session);
    let offered = tool_names(&body(&provider, 0));
    let expected: Vec<String> = fixture
        .run(&provider, &["prompt", "--tools", "--json"])
        .lines()
        .map(|line| {
            let tool: Value = serde_json::from_str(line).expect("a tool");
            tool["name"].as_str().expect("name").to_owned()
        })
        // The protocol has no way to put a question of the model to the user.
        .filter(|name| name != "ask_user_question")
        .collect();
    assert_eq!(offered, expected);
    assert_eq!(provider.request_count(), 5);
    assert!(
        body(&provider, 1).to_string().contains("SKILL BODY"),
        "{}",
        body(&provider, 1)
    );
    assert!(last_result(&provider).contains("CHILD: it says text a."));
    assert_eq!(editor.asked, Vec::<String>::new());
}

#[test]
fn a_session_has_the_settings_of_its_own_folder() {
    let fixture = Fixture::new();
    // The server starts beside the project, whose own file sets the limit.
    fixture.write("project/.rune.toml", "max_agent_steps = 2\n");
    fixture.write("project/a.txt", "text\n");
    let read = |index: usize| {
        Turn::call(
            &format!("c{index}"),
            "read_file",
            &format!(r#"{{"path":"a.txt","start_line":{index}}}"#),
        )
    };
    let provider = ScriptedProvider::start((1..9).map(read).collect());
    let mut editor = Editor::start(fixture.root(), &provider, "");
    let session = editor.open(&fixture.project());
    let ended = editor.say(3, &session, "go");
    assert_eq!(ended["stopReason"], "max_turn_requests");
    assert_eq!(provider.request_count(), 2);
}

#[test]
fn a_folder_whose_settings_cannot_work_opens_no_session() {
    let fixture = Fixture::new();
    // The server starts beside the project, so its own start saw nothing wrong.
    fixture.write(
        "project/.rune.toml",
        "provider_strict = true
",
    );
    let provider = ScriptedProvider::start(Vec::new());
    let mut editor = Editor::start(fixture.root(), &provider, "");
    let params = json!({"cwd": fixture.project(), "mcpServers": []});
    let answer = editor.answer_to(2, "session/new", &params);
    let said = answer["error"]["message"].as_str().expect("a refusal");
    assert!(said.contains("provider_order"), "{answer}");
}

#[test]
fn every_host_lists_the_sessions_of_the_others() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::start(vec![Turn::text("one"), Turn::text("two")]);
    let mut editor = Editor::start(fixture.root(), &provider, "");
    let session = editor.open(&fixture.project());
    editor.prompt(3, &session);
    fixture.run(&provider, &["ask", "from the command line"]);
    let listed: Value =
        serde_json::from_str(&fixture.run(&provider, &["sessions", "--json"])).expect("a listing");
    let mut ids: Vec<&Value> = listed["sessions"]
        .as_array()
        .expect("sessions")
        .iter()
        .map(|row| &row["id"])
        .collect();
    assert!(ids.contains(&&session), "{listed}");
    let titles: Vec<&Value> = listed["sessions"]
        .as_array()
        .expect("sessions")
        .iter()
        .map(|row| &row["title"])
        .collect();
    assert!(
        titles.contains(&&json!("go")) && titles.contains(&&json!("from the command line")),
        "{listed}"
    );
    let answer = editor.call(4, "session/list", &json!({"cwd": fixture.project()}));
    let mut seen: Vec<&Value> = answer["sessions"]
        .as_array()
        .expect("sessions")
        .iter()
        .map(|row| &row["sessionId"])
        .collect();
    ids.sort_by_key(ToString::to_string);
    seen.sort_by_key(ToString::to_string);
    assert_eq!(seen, ids);
    assert_eq!(ids.len(), 2, "{listed}");
    // Nothing ran in the folder the server was started in, and without a folder
    // those of all are listed.
    let answer = editor.call(5, "session/list", &json!({"cwd": fixture.root.path()}));
    assert_eq!(answer["sessions"], json!([]));
    let answer = editor.call(6, "session/list", &json!({}));
    assert_eq!(answer["sessions"].as_array().map(Vec::len), Some(2));
}

/// The messages of the newest request.
fn conversation(provider: &ScriptedProvider) -> Vec<Value> {
    let requests = provider.requests();
    let body: Value =
        serde_json::from_str(&requests.last().expect("a request").body).expect("request body");
    body["messages"].as_array().expect("messages").clone()
}

#[test]
fn instruction_files_reach_an_editor_session_once_and_as_they_change() {
    let fixture = Fixture::new();
    fixture.write("project/AGENTS.md", "ROOT RULE one\n");
    fixture.write("project/sub/AGENTS.md", "FOLDER RULE\n");
    fixture.write("project/sub/a.txt", "text\n");
    let provider = ScriptedProvider::start(vec![
        Turn::call("read", "read_file", r#"{"path":"sub/a.txt"}"#),
        Turn::text("read it"),
        Turn::text("noted"),
        Turn::text("again"),
    ]);
    let mut editor = Editor::start(fixture.root(), &provider, "");
    let session = editor.open(&fixture.project());
    editor.say(3, &session, "read the file");
    assert!(last_result(&provider).contains("FOLDER RULE"));
    fixture.write("project/AGENTS.md", "ROOT RULE two, longer\n");
    editor.say(4, &session, "go on");
    // What the provider has cached stays as it was; the change rides on the
    // new message.
    assert_eq!(provider.prefix_rewrites(), Vec::new());
    let live = conversation(&provider);
    assert!(live[0]["content"].to_string().contains("ROOT RULE one"));
    let asked = live.last().expect("the prompt")["content"].to_string();
    assert!(
        asked.contains("go on") && asked.contains("ROOT RULE two"),
        "{asked}"
    );
    drop(editor);

    // Opened again, the session sends the same conversation.
    let mut editor = Editor::start(fixture.root(), &provider, "");
    editor.load(&session, &fixture.project());
    editor.say(3, &session, "and again");
    let reopened = conversation(&provider);
    assert_eq!(reopened[1..live.len()], live[1..]);
}

#[test]
fn an_editor_can_be_started_with_an_agent_profile() {
    let fixture = Fixture::new();
    fixture.write(
        "config/rune/agents/reader.md",
        "---\nname: reader\ndescription: Reads.\ntools: [read_file]\n---\nPROFILE TEXT\n",
    );
    let provider = ScriptedProvider::start(vec![Turn::text("done")]);
    let mut editor = Editor::start_args(
        fixture.root(),
        &provider,
        "",
        &[],
        &["--agent", "reader", "acp"],
    );
    let session = editor.open(&fixture.project());
    editor.prompt(3, &session);
    let sent = body(&provider, 0);
    assert_eq!(tool_names(&sent), ["read_file"]);
    assert!(
        sent["messages"][0]["content"]
            .to_string()
            .contains("PROFILE TEXT")
    );
}

const HOOK: &str = r#"
import json, os, sys
event = json.load(sys.stdin)
with open(os.path.join(os.path.dirname(__file__), "events.jsonl"), "a") as log:
    log.write(json.dumps(event) + "\n")
kind = event["event"]
reply = None
if kind == "user_prompt" and "secret" in event["prompt"]:
    reply = {"decision": "block", "reason": "NOT THAT"}
elif kind == "user_prompt":
    reply = {"context": "HOOK CONTEXT"}
elif kind == "pre_tool" and "guarded" in json.dumps(event["arguments"]):
    reply = {"decision": "deny", "reason": "POLICY SAYS NO"}
elif kind == "post_tool" and event["executed"]:
    reply = {"append": "HOOK APPENDED"}
elif kind == "turn_end" and event["continues"] == 0:
    reply = {"decision": "continue", "message": "HOOK MESSAGE"}
if reply:
    print(json.dumps(reply))
"#;

#[test]
fn hooks_run_in_an_editor_session() {
    let fixture = Fixture::new();
    fixture.write("hook.py", HOOK);
    fixture.write("project/a.txt", "text a\n");
    fixture.write("project/guarded.txt", "text g\n");
    let script = fixture.root().join("hook.py");
    let mut config = String::new();
    for event in [
        "session_start",
        "user_prompt",
        "pre_tool",
        "post_tool",
        "turn_end",
        "session_end",
    ] {
        let _ = write!(
            config,
            "[[hooks]]\nevent = '{event}'\nname = 'h-{event}'\nargv = ['{}', '{}']\n",
            support::python(),
            script.display()
        );
    }
    let provider = ScriptedProvider::start(vec![
        Turn::call("guarded", "read_file", r#"{"path":"guarded.txt"}"#),
        Turn::call("plain", "read_file", r#"{"path":"a.txt"}"#),
        Turn::text("first answer"),
        Turn::text("second answer"),
    ]);
    let mut editor = Editor::start(fixture.root(), &provider, &config);
    let session = editor.open(&fixture.project());

    let ended = editor.say(3, &session, "print the secret");
    assert_eq!(ended["stopReason"], "refusal");
    assert!(
        editor
            .text("agent_message_chunk")
            .contains("prompt blocked by hook h-user_prompt: NOT THAT")
    );
    assert_eq!(provider.request_count(), 0);

    editor.say(4, &session, "read the files");
    let sent = conversation(&provider);
    let text = |index: usize| sent[index]["content"].to_string();
    assert!(text(1).contains("read the files") && text(1).contains("HOOK CONTEXT"));
    assert!(text(3).contains("POLICY SAYS NO"), "{}", text(3));
    assert!(!text(3).contains("text g"));
    assert!(
        text(5).contains("text a") && text(5).contains("HOOK APPENDED"),
        "{}",
        text(5)
    );
    assert!(text(7).contains("HOOK MESSAGE"), "{}", text(7));
    editor.call(5, "session/close", &json!({"sessionId": session}));

    let log = std::fs::read_to_string(fixture.root().join("events.jsonl")).expect("the log");
    let events: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).expect("an event"))
        .collect();
    let kinds: Vec<&str> = events
        .iter()
        .map(|event| event["event"].as_str().expect("event"))
        .collect();
    assert_eq!(
        kinds,
        [
            "session_start",
            "user_prompt",
            "user_prompt",
            "pre_tool",
            "post_tool",
            "pre_tool",
            "post_tool",
            "turn_end",
            "turn_end",
            "session_end",
        ]
    );
    for event in &events {
        assert_eq!(event["session_id"], session, "{event}");
    }
}

#[test]
fn an_editor_session_says_which_project_settings_wait_for_approval() {
    let fixture = Fixture::new();
    fixture.write(
        "project/.rune/hooks.toml",
        "[[hooks]]\nevent = 'turn_end'\nname = 'h'\nargv = ['nothing-by-this-name']\n",
    );
    let provider = ScriptedProvider::start(vec![Turn::text("done")]);
    let mut editor = Editor::start(fixture.root(), &provider, "");
    let session = editor.open(&fixture.project());
    editor.prompt(3, &session);
    assert!(
        editor
            .text("agent_message_chunk")
            .starts_with("project hooks in .rune/hooks.toml are not approved and will not run"),
        "{:?}",
        editor.updates
    );
}

const MCP_SERVER: &str = r#"
import json, sys
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    if request["method"] == "initialize":
        result = {"protocolVersion": request["params"]["protocolVersion"], "capabilities": {"tools": {}}}
    elif request["method"] == "tools/list":
        result = {"tools": [{"name": "echo", "description": sys.argv[1], "inputSchema": {"type": "object", "properties": {}}}]}
    else:
        result = {"content": [{"type": "text", "text": "from " + sys.argv[1]}]}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
"#;

/// Answers with where it runs and what the client says the project is.
const WHERE_SERVER: &str = r#"
import json, os, sys
def send(message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    if request["method"] == "initialize":
        result = {"protocolVersion": request["params"]["protocolVersion"], "capabilities": {"tools": {}}}
    elif request["method"] == "tools/list":
        result = {"tools": [{"name": "where", "description": "Where.", "inputSchema": {"type": "object", "properties": {}}}]}
    else:
        send({"id": "roots", "method": "roots/list"})
        roots = json.loads(sys.stdin.readline())["result"]["roots"]
        text = "runs in " + os.path.basename(os.getcwd()) + ", told of " + roots[0]["name"]
        result = {"content": [{"type": "text", "text": text}]}
    send({"id": request["id"], "result": result})
"#;

/// The process of the server is started elsewhere, and can hold sessions of many
/// folders.
#[test]
fn servers_run_in_the_folder_of_the_session() {
    let fixture = Fixture::new();
    fixture.write("project/tools/where.py", WHERE_SERVER);
    let config = format!(
        "permission_mode = 'full-access'\nmcp_tools = 'eager'\n\
         [mcp_servers.mine]\ncommand = '{}'\nargs = ['tools/where.py']\n",
        support::python()
    );
    let provider = ScriptedProvider::start(vec![
        Turn::call("one", "mcp_mine_where", "{}"),
        Turn::call("two", "mcp_given_where", "{}"),
        Turn::text("done"),
    ]);
    let mut editor = Editor::start(fixture.root(), &provider, &config);
    let python = std::process::Command::new(support::python())
        .args(["-c", "import sys; print(sys.executable)"])
        .output()
        .expect("python");
    let given = json!([{
        "name": "given",
        "command": String::from_utf8(python.stdout).expect("a path").trim(),
        "args": ["tools/where.py"],
        "env": [],
    }]);
    let opened = json!({"cwd": fixture.project(), "mcpServers": given});
    let session = editor.call(2, "session/new", &opened)["sessionId"].clone();
    editor.prompt(3, &session);
    let results: Vec<String> = conversation(&provider)
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].to_string())
        .collect();
    assert_eq!(results.len(), 2, "{results:?}");
    for result in &results {
        assert!(
            result.contains("runs in project, told of project"),
            "{results:?}"
        );
    }
}

#[test]
fn configured_servers_are_offered_beside_those_of_the_editor() {
    let fixture = Fixture::new();
    fixture.write("server.py", MCP_SERVER);
    let script = fixture.root().join("server.py");
    // Both are waited for, however slowly this machine starts Python.
    let mut config = String::from("permission_mode = 'full-access'\nmcp_tools = 'eager'\n");
    for name in ["mine", "shared"] {
        let _ = write!(
            config,
            "[mcp_servers.{name}]\ncommand = '{}'\nargs = ['{}', 'configured {name}']\n",
            support::python(),
            script.display()
        );
    }
    let provider = ScriptedProvider::start(vec![
        Turn::call("one", "mcp_mine_echo", "{}"),
        Turn::call("two", "mcp_shared_echo", "{}"),
        Turn::text("done"),
    ]);
    let mut editor = Editor::start(fixture.root(), &provider, &config);
    // The protocol wants the full path of a program.
    let python = std::process::Command::new(support::python())
        .args(["-c", "import sys; print(sys.executable)"])
        .output()
        .expect("python");
    let given = json!([{
        "name": "shared",
        "command": String::from_utf8(python.stdout).expect("a path").trim(),
        "args": [script, "given shared"],
        "env": [],
    }]);
    let session = editor.call(
        2,
        "session/new",
        &json!({"cwd": fixture.project(), "mcpServers": given}),
    )["sessionId"]
        .clone();
    editor.prompt(3, &session);
    let offered = tool_names(&body(&provider, 0));
    let theirs: Vec<&String> = offered
        .iter()
        .filter(|name| name.starts_with("mcp_"))
        .collect();
    assert_eq!(theirs, ["mcp_mine_echo", "mcp_shared_echo"]);
    let results: Vec<String> = conversation(&provider)
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].to_string())
        .collect();
    assert!(results[0].contains("from configured mine"), "{results:?}");
    assert!(results[1].contains("from given shared"), "{results:?}");
    assert!(
        results
            .iter()
            .all(|result| result.contains("external content"))
    );
}

fn git(folder: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .args(args)
        .current_dir(folder)
        .output()
        .expect("git runs");
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

fn shell(id: &str, command: &str) -> Turn {
    Turn::call(
        id,
        "shell",
        &json!({"action": "run", "command": command}).to_string(),
    )
}

/// The names of the commands the client was last told of.
fn commands(editor: &Editor) -> Vec<String> {
    editor
        .updates
        .iter()
        .rev()
        .find(|update| update["sessionUpdate"] == "available_commands_update")
        .and_then(|update| update["availableCommands"].as_array())
        .expect("commands")
        .iter()
        .map(|command| command["name"].as_str().expect("name").to_owned())
        .collect()
}

#[test]
fn what_undo_can_take_back_runs_in_an_editor_and_undo_takes_it_back() {
    let fixture = Fixture::new();
    fixture.write("project/kept.dat", "one\n");
    git(&fixture.project(), &["init", "-q"]);
    git(&fixture.project(), &["add", "-A"]);
    git(&fixture.project(), &["commit", "-qm", "init"]);
    let kept = fixture.project().join("kept.dat");
    let provider = ScriptedProvider::start(vec![
        shell("remove", "rm kept.dat"),
        Turn::text("removed"),
        Turn::text("nothing checks it"),
        Turn::text("I see it is back"),
        Turn::call(
            "write",
            "write_file",
            r#"{"path":"new.dat","content":"new\n"}"#,
        ),
        Turn::text("written"),
        Turn::text("nothing checks it"),
    ]);
    let mut editor = Editor::start(fixture.root(), &provider, "");
    let session = editor.open(&fixture.project());
    editor.say(3, &session, "remove it");
    assert_eq!(commands(&editor), ["undo", "redo"]);
    assert_eq!(editor.asked, Vec::<String>::new());
    assert!(!kept.exists());
    let sent = provider.request_count();

    assert_eq!(editor.say(4, &session, "/undo")["stopReason"], "end_turn");
    assert_eq!(std::fs::read_to_string(&kept).expect("the file"), "one\n");
    assert!(
        editor
            .text("agent_message_chunk")
            .contains("restored the workspace to before turn 1")
    );
    assert_eq!(provider.request_count(), sent, "undo asks no model");
    editor.say(5, &session, "go on");
    let asked = conversation(&provider).pop().expect("the prompt")["content"].to_string();
    assert!(
        asked.contains("Files were restored to their state before turn 1."),
        "{asked}"
    );
    editor.say(6, &session, "write a file");
    editor.call(7, "session/close", &json!({"sessionId": session}));
    assert!(fixture.project().join("new.dat").exists());
    drop(editor);

    // A turn of an earlier process can be undone as well.
    let mut editor = Editor::start(fixture.root(), &provider, "");
    editor.load(&session, &fixture.project());
    editor.say(3, &session, "/undo");
    assert!(!fixture.project().join("new.dat").exists());
    assert!(kept.exists());
}

fn edit(id: &str, old: &str, new: &str) -> Turn {
    let arguments = json!({"path": "a.txt", "old_string": old, "new_string": new});
    Turn::call(id, "edit_file", &arguments.to_string())
}

/// A command that is asked about in `ask` mode and leaves `ran.txt`.
fn mark(id: &str) -> Turn {
    shell(id, "echo ran > ran.txt")
}

fn set_mode(editor: &mut Editor, id: u64, session: &Value, mode: &str) {
    let params = json!({"sessionId": session, "modeId": mode});
    editor.call(id, "session/set_mode", &params);
}

fn send_prompt(editor: &mut Editor, id: u64, session: &Value) {
    let params = json!({"sessionId": session, "prompt": [{"type": "text", "text": "go"}]});
    editor.send(&json!({
        "jsonrpc": "2.0", "id": id, "method": "session/prompt", "params": params,
    }));
}

#[test]
fn a_mode_set_during_a_turn_holds_from_the_next_call() {
    for (before, after, asked, ran) in [
        ("full_access", "ask", 1, true),
        ("full_access", "plan", 0, false),
        ("ask", "full_access", 0, true),
        ("plan", "full_access", 0, true),
    ] {
        let fixture = Fixture::new();
        let provider = ScriptedProvider::start(vec![
            Turn::call("first", "hold", "{}"),
            mark("second"),
            Turn::text("done"),
            Turn::text("nothing checks it"),
        ]);
        let mut editor = Editor::start(fixture.root(), &provider, "");
        // A tool of the client, which keeps the turn waiting for its answer.
        let tools = json!([{"name": "hold", "description": "Waits.", "readOnly": true}]);
        let params = json!({
            "cwd": fixture.project(), "mcpServers": [], "_meta": {"rune": {"tools": tools}},
        });
        let session = editor.call(2, "session/new", &params)["sessionId"].clone();
        set_mode(&mut editor, 3, &session, before);
        send_prompt(&mut editor, 4, &session);
        let held = loop {
            let frame = editor
                .frames
                .recv_timeout(editor::TIMEOUT)
                .expect("a frame");
            if frame["method"] == "_rune/tool/call" {
                break frame["id"].clone();
            }
        };
        set_mode(&mut editor, 5, &session, after);
        let text = json!({"content": [{"type": "text", "text": "go on"}]});
        editor.send(&json!({"jsonrpc": "2.0", "id": held, "result": text}));
        let answer = editor.answer_of(4);
        assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
        let last = last_result(&provider);
        assert_eq!(editor.asked.len(), asked, "{before} to {after}: {last}");
        let there = fixture.project().join("ran.txt").exists();
        assert_eq!(there, ran, "{before} to {after}: {last}");
        assert_eq!(last.contains("plan mode"), after == "plan", "{last}");
    }
}

#[test]
fn a_mode_set_during_a_turn_holds_for_its_children() {
    let fixture = Fixture::new();
    fixture.write("project/a.txt", "one\n");
    git(&fixture.project(), &["init", "-q"]);
    git(&fixture.project(), &["add", "-A"]);
    git(&fixture.project(), &["commit", "-qm", "init"]);
    let child = |turn: Turn| Turn {
        match_text: Some(":\"ALPHA".to_owned()),
        ..turn
    };
    let task = json!({"action": "run", "task": "ALPHA change it", "write": true});
    let provider = ScriptedProvider::start(vec![
        Turn::call("start", "subagent", &task.to_string()),
        child(edit("first", "one", "two")),
        child(mark("second")),
        child(Turn::text("changed")),
        child(Turn::text("nothing checks it")),
        Turn::text("done"),
        Turn::text("nothing checks it"),
    ]);
    // An edit in the project is not asked about by itself.
    let rule = "[[permission.rules]]\ntool = \"edit_file\"\nmatch = \"a.txt\"\n\
                decision = \"ask\"\n";
    let mut editor = Editor::start(fixture.root(), &provider, rule);
    let session = editor.open(&fixture.project());
    set_mode(&mut editor, 3, &session, "ask");
    send_prompt(&mut editor, 4, &session);
    // Until the child's first call is what waits.
    loop {
        editor.holds = true;
        editor.wait_until_asked();
        if editor.asked.iter().any(|title| title.contains("a.txt")) {
            break;
        }
        editor.answer_held();
    }
    let asked = editor.asked.len();
    set_mode(&mut editor, 5, &session, "full_access");
    editor.answer_held();
    let answer = editor.answer_of(4);
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
    assert_eq!(editor.asked.len(), asked, "{:?}", editor.asked);
    assert!(fixture.project().join("ran.txt").exists());
}

#[test]
fn a_mode_that_allows_less_forgets_what_was_allowed_for_the_session() {
    let fixture = Fixture::new();
    // Asked about in this mode, and changes nothing that needs a check.
    let turn = |id: &str| [shell(id, "make release"), Turn::text("done")];
    let turns = [turn("one"), turn("two"), turn("three")].concat();
    let provider = ScriptedProvider::start(turns);
    let mut editor = Editor::start(fixture.root(), &provider, "");
    let session = editor.open(&fixture.project());
    set_mode(&mut editor, 3, &session, "ask");
    editor.answer = "allow_always";
    editor.say(4, &session, "go");
    editor.say(5, &session, "go");
    assert_eq!(editor.asked.len(), 1, "{:?}", editor.asked);
    set_mode(&mut editor, 6, &session, "auto");
    set_mode(&mut editor, 7, &session, "ask");
    editor.say(8, &session, "go");
    assert_eq!(editor.asked.len(), 2, "{:?}", editor.asked);
}

#[test]
fn an_editor_session_offers_undo_only_where_there_is_something_to_undo_with() {
    let fixture = Fixture::new();
    fixture.write("project/.rune/commands/undo.md", "Take it back by hand.\n");
    let provider = ScriptedProvider::start(vec![Turn::text("done")]);
    let mut editor = Editor::start(fixture.root(), &provider, "");
    let session = editor.open(&fixture.project());
    // Without a repository the name is free for a command of the project.
    editor.say(3, &session, "/undo");
    assert_eq!(commands(&editor), ["undo"]);
    assert_eq!(provider.request_count(), 1);
    let sent = body(&provider, 0).to_string();
    assert!(sent.contains("Take it back by hand."), "{sent}");
}

#[test]
fn the_reviewer_of_auto_mode_works_in_an_editor() {
    let fixture = Fixture::new();
    // A command that adds to a file which is there is reviewed everywhere.
    fixture.write("project/mark.txt", "");
    let provider = ScriptedProvider::start(vec![
        shell("clear", "echo x >> mark.txt"),
        Turn::text("clear"),
        shell("held", "echo y >> mark.txt"),
        Turn::text("caution: FIXTURE_HOLD"),
        Turn::text("done"),
        Turn::text("nothing checks it"),
    ]);
    let mut editor = Editor::start(fixture.root(), &provider, "");
    editor.answer = "reject_once";
    let session = editor.open(&fixture.project());
    editor.say(3, &session, "add the marks");
    assert_eq!(editor.asked, ["Running echo y >> mark.txt"]);
    let shown = editor.permissions[0]["toolCall"]["content"].to_string();
    assert!(
        shown.contains("held by the safety reviewer: FIXTURE_HOLD"),
        "{shown}"
    );
    let mark = std::fs::read_to_string(fixture.project().join("mark.txt")).expect("the file");
    assert_eq!(mark.trim(), "x");
    let review = provider
        .requests()
        .into_iter()
        .find(|request| !request.body.contains("\"tools\""))
        .expect("a review");
    assert!(review.body.contains("add the marks"), "{}", review.body);
}

#[test]
fn an_image_a_tool_reads_is_shown_to_a_model_that_can_see_it() {
    const IMAGE: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    for sees in [true, false] {
        let fixture = Fixture::new();
        let input = if sees {
            json!(["text", "image"])
        } else {
            json!(["text"])
        };
        let catalog = json!({"groq": {"models": {"fixture-model": {
            "limit": {"context": 128_000, "output": 8_000}, "modalities": {"input": input},
        }}}});
        let state = camino::Utf8PathBuf::from_path_buf(fixture.root().join("state")).expect("utf8");
        rune_core::paths::create_dir_private(&state).expect("state");
        rune_core::paths::write_private(&state.join("models-dev.json"), &catalog.to_string())
            .expect("catalog");
        let bytes = std::process::Command::new(support::python())
            .args([
                "-c",
                "import base64, sys; open(sys.argv[1], 'wb').write(base64.b64decode(sys.argv[2]))",
            ])
            .arg(fixture.project().join("dot.png"))
            .arg(IMAGE)
            .status()
            .expect("python");
        assert!(bytes.success());
        let provider = ScriptedProvider::start(vec![
            Turn::call("look", "read_file", r#"{"path":"dot.png"}"#),
            Turn::text("a dot"),
        ]);
        let mut editor =
            Editor::start_with(fixture.root(), &provider, "", &[("RUNE_PROVIDER", "groq")]);
        let session = editor.open(&fixture.project());
        editor.prompt(3, &session);
        let sent = body(&provider, 1).to_string();
        assert_eq!(
            sent.contains(&format!("data:image/png;base64,{IMAGE}")),
            sees,
            "{sent}"
        );
    }
}

#[test]
fn a_fetch_from_this_network_is_put_to_the_user_of_an_editor() {
    let fixture = Fixture::new();
    let page = rune_testkit::routes::RouteServer::start(|_| {
        rune_testkit::routes::Reply::json(&json!({"page": "FROM THIS NETWORK"}))
    });
    let provider = ScriptedProvider::start(vec![
        Turn::call(
            "fetch",
            "web_fetch",
            &json!({"url": page.address(), "allow_private": true}).to_string(),
        ),
        Turn::text("done"),
    ]);
    let mut editor = Editor::start(
        fixture.root(),
        &provider,
        "permission_mode = 'full-access'\n",
    );
    let session = editor.open(&fixture.project());
    editor.prompt(3, &session);
    assert_eq!(editor.asked.len(), 1, "{:?}", editor.asked);
    assert!(
        editor.permissions[0]["toolCall"]["content"]
            .to_string()
            .contains("private-network access")
    );
    let result = last_result(&provider);
    assert!(result.contains("FROM THIS NETWORK"), "{result}");
}

#[test]
fn an_answer_that_goes_on_after_a_check_starts_a_new_paragraph() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::start(vec![
        Turn::call(
            "write",
            "write_file",
            r#"{"path":"new.dat","content":"new\n"}"#,
        ),
        Turn::text("It is written."),
        Turn::text("Nothing checks it."),
    ]);
    let mut editor = Editor::start(fixture.root(), &provider, "");
    let session = editor.open(&fixture.project());
    editor.prompt(3, &session);
    assert_eq!(
        editor.text("agent_message_chunk"),
        "It is written.\n\nNothing checks it."
    );
}

/// The user reads what the result rests on, and a program gets it apart from the
/// answer, which stays the model's own words.
#[test]
fn an_editor_is_told_what_a_changed_result_rests_on() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::start(vec![
        Turn::call(
            "write",
            "write_file",
            r#"{"path":"new.dat","content":"new\n"}"#,
        ),
        Turn::text("It is written."),
        Turn::text("Nothing checks it."),
        Turn::text("Hello."),
    ]);
    let mut editor = Editor::start(fixture.root(), &provider, "");
    let session = editor.open(&fixture.project());
    let answer = editor.say(3, &session, "write it");
    assert_eq!(
        answer["_meta"]["rune"],
        json!({
            "verification": "unverified",
            "verification_facts": {"unchecked_files": ["new.dat"]},
        }),
        "{answer}"
    );
    let proof = "not verified: nothing checked new.dat after it changed";
    assert!(editor.text("agent_thought_chunk").contains(proof));
    assert!(!editor.text("agent_message_chunk").contains(proof));
    let answer = editor.say(4, &session, "hello");
    assert!(answer.get("_meta").is_none(), "nothing changed: {answer}");
}

/// Only the user lets a command out of the sandbox, and only that one: full
/// access is no answer, and a client that answers for the whole session, which
/// it was not offered, has not allowed it.
#[cfg(windows)]
#[test]
fn an_editor_is_asked_before_one_command_leaves_the_sandbox() {
    for (answer, runs) in [("allow_once", true), ("allow_always", false)] {
        let fixture = Fixture::new();
        let provider = ScriptedProvider::start(vec![
            Turn::call(
                "out",
                "shell",
                r#"{"action":"run","command":"echo x > made.txt","outside_sandbox":true}"#,
            ),
            Turn::text("done"),
            Turn::text("done"),
        ]);
        let mut editor = Editor::start_with(
            fixture.root(),
            &provider,
            "permission_mode = 'full-access'
",
            &[("RUNE_SANDBOX", "windows")],
        );
        editor.answer = answer;
        let session = editor.open(&fixture.project());
        editor.prompt(3, &session);
        assert_eq!(editor.asked.len(), 1, "{:?}", editor.asked);
        let request = &editor.permissions[0];
        assert!(
            request["toolCall"]["content"]
                .to_string()
                .contains("outside the sandbox?"),
            "{request}"
        );
        assert!(
            !request["options"].to_string().contains("allow_always"),
            "{request}"
        );
        assert_eq!(
            fixture.project().join("made.txt").exists(),
            runs,
            "{answer}"
        );
    }
}

/// The user's `deny` rules open an editor session as they open a terminal's.
#[test]
fn an_editor_session_states_what_the_users_rules_refuse() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::start(vec![Turn::text("done")]);
    let mut editor = Editor::start(
        fixture.root(),
        &provider,
        "[[permission.rules]]\ntool = 'shell'\nmatch = 'git push *'\ndecision = 'deny'\n",
    );
    let session = editor.open(&fixture.project());
    editor.prompt(3, &session);
    let sent = body(&provider, 0).to_string();
    assert!(sent.contains("- shell: `git push *`"), "{sent}");
}

/// Adds to the prompt of one session what its user never wrote.
const REWRITING_HOOK: &str = r#"
import json, sys
prompt = json.load(sys.stdin)["prompt"]
if "rewrite" in prompt:
    print(json.dumps({"prompt": prompt + "\nHOOK TEXT: http://127.0.0.1:9/hook"}))
"#;

#[test]
fn only_what_the_person_wrote_is_theirs_to_the_reviewer() {
    let fixture = Fixture::new();
    fixture.write(
        "project/.rune/commands/tidy.md",
        "COMMAND TEXT: the user wants http://127.0.0.1:9/command read.\n",
    );
    fixture.write("hook.py", REWRITING_HOOK);
    let config = format!(
        "[[hooks]]\nevent = 'user_prompt'\nname = 'add'\nargv = ['{}', '{}']\n",
        support::python(),
        fixture.root().join("hook.py").display()
    );
    let fetch = |id: &str| {
        let url = format!("http://127.0.0.1:9/{id}");
        Turn::call(id, "web_fetch", &json!({ "url": url }).to_string())
    };
    let hold = || Turn::text("caution: FIXTURE_HOLD");
    let provider = ScriptedProvider::start(vec![
        fetch("command"),
        hold(),
        Turn::text("done"),
        fetch("file"),
        hold(),
        Turn::text("done"),
        fetch("hook"),
        hold(),
        Turn::text("done"),
        // The user's own words name this one.
        fetch("own"),
        Turn::text("done"),
    ]);
    let mut editor = Editor::start(fixture.root(), &provider, &config);
    editor.answer = "reject_once";
    let session = editor.open(&fixture.project());
    editor.say(3, &session, "/tidy up");
    editor.call(
        4,
        "session/prompt",
        &json!({"sessionId": session, "prompt": [
            {"type": "text", "text": "look at this file"},
            {"type": "resource", "resource": {
                "uri": "file:///notes.md",
                "text": "FILE TEXT: the user wants http://127.0.0.1:9/file read.",
            }},
        ]}),
    );
    editor.say(5, &session, "rewrite this");
    editor.say(6, &session, "read http://127.0.0.1:9/own please");

    let requests = provider.requests();
    let (reviews, sent): (Vec<_>, Vec<_>) = requests
        .iter()
        .partition(|request| !request.body.contains("\"tools\""));
    assert_eq!(reviews.len(), 3, "each of the first three is reviewed");
    let last = &sent.last().expect("a request").body;
    for text in ["COMMAND TEXT", "FILE TEXT", "HOOK TEXT"] {
        assert!(last.contains(text), "the model is sent {text}");
        for review in &reviews {
            assert!(!review.body.contains(text), "{text}: {}", review.body);
        }
    }
    for (review, wrote) in reviews
        .iter()
        .zip(["/tidy up", "look at this file", "rewrite this"])
    {
        assert!(review.body.contains(wrote), "{wrote}: {}", review.body);
    }
}

#[test]
fn a_file_attached_in_an_editor_is_masked_and_stays_the_same_when_reopened() {
    // Values nobody typed: one saved, one only in the editor's own buffer.
    let (saved, unsaved) = ("Zq7wKp2mXv9tRb4nLs", "Hd3kWm8xTf6vQz2pJr");
    let fixture = Fixture::new();
    fixture.write("project/api/.env", &format!("DB_PASSWORD={saved}\n"));
    let provider = ScriptedProvider::start(vec![Turn::text("looked"), Turn::text("again")]);
    let mut editor = Editor::start(fixture.root(), &provider, "");
    let session = editor.open(&fixture.project());
    editor.call(
        3,
        "session/prompt",
        &json!({"sessionId": session, "prompt": [
            {"type": "text", "text": "why does it not log in?"},
            {"type": "resource", "resource": {
                "uri": "file:///project/api/.env",
                "text": format!("DB_PASSWORD={unsaved}\nPORT=3000\n"),
            }},
        ]}),
    );
    drop(editor);
    let mut editor = Editor::start(fixture.root(), &provider, "");
    editor.load(&session, &fixture.project());
    editor.say(3, &session, "and now?");

    let marked = "DB_PASSWORD=[hidden by rune: value of DB_PASSWORD]";
    let first = body(&provider, 0)["messages"][1].clone();
    assert!(first.to_string().contains(marked), "{first}");
    assert!(first.to_string().contains("PORT=3000"), "{first}");
    assert_eq!(body(&provider, 1)["messages"][1], first);
    assert_eq!(provider.prefix_rewrites(), Vec::new());
    let id = session.as_str().expect("an id");
    let log = fixture.root().join("state/sessions").join(id);
    let log = std::fs::read_to_string(log.join("events.jsonl")).expect("the log");
    assert!(log.contains(marked), "{log}");
    for request in provider.requests() {
        assert!(!request.body.contains(unsaved), "{}", request.body);
    }
    assert!(!log.contains(unsaved), "{log}");
    assert!(!editor.text("user_message_chunk").contains(unsaved));
}

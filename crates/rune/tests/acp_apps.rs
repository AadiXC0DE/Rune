//! `rune acp` as the applications that drive coding agents use it.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

#[path = "support/editor.rs"]
mod editor;
mod support;
use editor::{Editor, rune};

use std::path::Path;

use rune_testkit::routes::{Reply, RouteServer};
use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::{Value, json};

/// What `rune usage --json` counts under this profile.
fn counted(root: &Path) -> Value {
    let output = rune(root, "http://127.0.0.1:9")
        .args(["usage", "--json"])
        .output()
        .expect("usage");
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).expect("json")
}

/// The last update of this kind.
fn last<'a>(editor: &'a Editor, kind: &str) -> &'a Value {
    editor
        .updates
        .iter()
        .rfind(|update| update["sessionUpdate"] == kind)
        .unwrap_or_else(|| panic!("no {kind}: {:?}", editor.updates))
}

const PRICED: &str = "[models.chat_completions]\nid = 'fixture-model'\n\
                      prices = { input = 1000000, output = 1000000 }\n";

#[test]
fn a_turn_says_what_it_used_with_its_children_and_the_session_what_it_cost() {
    let root = tempfile::tempdir().expect("temporary directory");
    std::fs::write(root.path().join("a.txt"), "text\n").expect("file");
    let provider = ScriptedProvider::start(vec![
        Turn::call(
            "delegate",
            "subagent",
            r#"{"action":"run","task":"Read a.txt."}"#,
        ),
        // The child's two requests.
        Turn::call("read", "read_file", r#"{"path":"a.txt"}"#),
        Turn::text("it says text"),
        Turn::text("done"),
        Turn::text("again"),
    ]);
    let mut editor = Editor::start(root.path(), &provider, PRICED);
    let session = editor.open(root.path());
    let first = editor.say(3, &session, "go")["usage"].clone();
    let total = counted(root.path());
    assert_eq!(total["requests"], 4, "{total}");
    let tokens = |name: &str| total["tokens"][name].as_u64().expect("a count");
    assert_eq!(first["inputTokens"], tokens("input_tokens"), "{total}");
    assert_eq!(first["outputTokens"], tokens("output_tokens"), "{total}");
    assert_eq!(
        first["totalTokens"].as_u64(),
        Some(tokens("input_tokens") + tokens("output_tokens"))
    );
    assert_eq!(first["cachedReadTokens"], tokens("cache_read_tokens"));

    // The next turn is counted by itself, the cost for the session.
    let second = editor.say(4, &session, "and again")["usage"].clone();
    let sent = provider.requests();
    let newest = sent.last().expect("a request");
    assert_eq!(second["inputTokens"], newest.prompt_tokens);
    assert_eq!(second["outputTokens"], newest.completion_tokens);
    let cost = &last(&editor, "usage_update")["cost"];
    let total = counted(root.path());
    let dollars: f64 = total["total_cost"]
        .as_str()
        .and_then(|cost| cost.trim_start_matches('$').parse().ok())
        .unwrap_or_else(|| panic!("{total}"));
    let said = cost["amount"].as_f64().expect("a cost");
    assert!((said - dollars).abs() < 1e-6, "{cost} against {total}");
}

#[test]
fn a_turn_that_is_stopped_says_what_it_used_until_then() {
    let root = tempfile::tempdir().expect("temporary directory");
    let provider = ScriptedProvider::start(vec![
        Turn::call(
            "c1",
            "shell",
            r#"{"action":"run","command":"echo not yet"}"#,
        ),
        Turn::text("must not be asked for"),
    ]);
    let config = format!("permission_mode = 'ask'\n{PRICED}");
    let mut editor = Editor::start(root.path(), &provider, &config);
    editor.holds = true;
    let session = editor.open(root.path());
    editor.send(
        &json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt",
        "params": {"sessionId": session, "prompt": [{"type": "text", "text": "go"}]}}),
    );
    editor.wait_until_asked();
    editor.notify("session/cancel", &json!({"sessionId": session}));
    let ended = editor.answer_of(3);
    assert_eq!(ended["result"]["stopReason"], "cancelled", "{ended}");
    let asked = &provider.requests()[0];
    let usage = &ended["result"]["usage"];
    assert_eq!(usage["inputTokens"], asked.prompt_tokens, "{ended}");
    assert_eq!(usage["outputTokens"], asked.completion_tokens, "{ended}");
    assert!(last(&editor, "usage_update")["cost"]["amount"].as_f64() > Some(0.0));
}

#[test]
fn what_a_provider_does_not_count_is_not_made_up() {
    let server = RouteServer::start(|_| {
        Reply::events(&[
            json!({"choices": [{"index": 0, "delta": {"content": "hello"}}]}),
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
        ])
    });
    let root = tempfile::tempdir().expect("temporary directory");
    let unused = ScriptedProvider::start(Vec::new());
    let address = format!("{}/v1", server.address());
    let mut editor = Editor::start_with(root.path(), &unused, "", &[("RUNE_BASE_URL", &address)]);
    let session = editor.open(root.path());
    let ended = editor.say(3, &session, "hi");
    assert_eq!(ended["stopReason"], "end_turn");
    assert_eq!(ended.get("usage"), None, "{ended}");
}

/// An editor sends what the user mentions as links between the pieces of the text,
/// and drops the pieces it gets back only when they are the ones it sent.
#[test]
fn an_editor_can_mention_a_file() {
    let root = tempfile::tempdir().expect("temporary directory");
    let provider = ScriptedProvider::start(vec![Turn::text("read it")]);
    let mut editor = Editor::start(root.path(), &provider, "");
    let session = editor.open(root.path());
    let blocks = json!([
        {"type": "text", "text": "Look at "},
        {"type": "resource_link", "name": "my file.rs", "uri": "file:///work/my%20file.rs"},
        {"type": "text", "text": " and stop."},
    ]);
    let params = json!({"sessionId": session, "prompt": blocks});
    let ended = editor.call(3, "session/prompt", &params);
    assert_eq!(ended["stopReason"], "end_turn");
    let sent = &provider.requests()[0].body;
    assert!(
        sent.contains("[my file.rs](file:///work/my%20file.rs)"),
        "{sent}"
    );
    let shown: Vec<&Value> = editor
        .updates
        .iter()
        .filter(|update| update["sessionUpdate"] == "user_message_chunk")
        .map(|update| &update["content"])
        .collect();
    assert_eq!(
        shown,
        blocks
            .as_array()
            .expect("blocks")
            .iter()
            .collect::<Vec<_>>()
    );
}

/// Where a client shows options it does not show the list of modes, so the mode is
/// one of them, and both tell of a change.
#[test]
fn the_mode_is_an_option_too() {
    let root = tempfile::tempdir().expect("temporary directory");
    let provider = ScriptedProvider::start(Vec::new());
    let mut editor = Editor::start(root.path(), &provider, "");
    let params = json!({"cwd": root.path(), "mcpServers": []});
    let opened = editor.call(2, "session/new", &params);
    let session = opened["sessionId"].clone();
    let mode = |state: &Value| {
        let options = state["configOptions"].as_array().expect("options");
        let mode = options.iter().find(|option| option["category"] == "mode");
        mode.expect("a mode")["currentValue"].clone()
    };
    assert_eq!(mode(&opened), "auto");
    let params = json!({"sessionId": session, "configId": "mode", "value": "plan"});
    let chosen = editor.call(3, "session/set_config_option", &params);
    assert_eq!(mode(&chosen), "plan");
    assert_eq!(
        last(&editor, "current_mode_update")["currentModeId"],
        "plan"
    );
    let params = json!({"sessionId": session, "modeId": "ask"});
    editor.call(4, "session/set_mode", &params);
    assert_eq!(mode(last(&editor, "config_option_update")), "ask");
    let params = json!({"sessionId": session, "configId": "mode", "value": "anything"});
    let refused = editor.answer_to(5, "session/set_config_option", &params);
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
}

/// Every file a patch touches is named, since a client may let changes inside the
/// folder through by itself.
#[test]
fn a_change_names_every_file_it_touches_and_shows_what_it_did() {
    let root = tempfile::tempdir().expect("temporary directory");
    std::fs::write(
        root.path().join("a.txt"),
        "one
",
    )
    .expect("file");
    std::fs::write(
        root.path().join("old.txt"),
        "gone
",
    )
    .expect("file");
    let patch = [
        "*** Begin Patch",
        "*** Update File: a.txt",
        "*** Move to: b.txt",
        "@@",
        "-one",
        "+two",
        "*** Delete File: old.txt",
        "*** End Patch",
    ]
    .join("\n");
    let provider = ScriptedProvider::start(vec![
        Turn::call("patch", "apply_patch", &json!({"input": patch}).to_string()),
        Turn::text("done"),
    ]);
    let mut editor = Editor::start(
        root.path(),
        &provider,
        "permission_mode = 'ask'\nedit_tool = 'patch'\n[limits]\nverification_reminders = 0\n\
         [[permission.rules]]\ntool = 'edit_file'\nmatch = '*'\ndecision = 'ask'\n",
    );
    let session = editor.open(root.path());
    editor.prompt(3, &session);
    let calls: Vec<&Value> = editor
        .updates
        .iter()
        .filter(|update| update["toolCallId"] == "patch")
        .collect();
    assert_eq!(calls.len(), 2, "{calls:?}");
    let named = |call: &Value| -> Vec<String> {
        let locations = call["locations"].as_array().expect("locations");
        let paths = locations
            .iter()
            .map(|at| at["path"].as_str().expect("path"));
        paths.map(str::to_owned).collect()
    };
    let expected = ["a.txt", "b.txt", "old.txt"].map(|name| {
        let path = root.path().join(name);
        path.to_str().expect("text").to_owned()
    });
    assert_eq!(named(calls[0]), expected);
    // The user is asked about each file, with the call it belongs to.
    let cards: Vec<&Value> = editor
        .permissions
        .iter()
        .map(|asked| &asked["toolCall"])
        .collect();
    let asked: Vec<Vec<String>> = cards.iter().map(|card| named(card)).collect();
    assert_eq!(asked, [&expected[..1], &expected[2..]]);
    for card in cards {
        assert_eq!(card["toolCallId"], "patch");
        assert_eq!(card["kind"], "edit");
        assert!(card["rawInput"]["path"].is_string(), "{card}");
    }
    // What the tool says in the end stands beside the change, not in its place.
    assert_eq!(calls[1]["status"], "completed", "{calls:?}");
    assert_eq!(calls[1]["content"][0], calls[0]["content"][0]);
    assert_eq!(calls[1]["content"][0]["newText"], "two");
    assert_eq!(calls[1]["content"][1]["type"], "content");
}

/// How a desktop application that drives many agents introduces itself when it
/// starts a conversation: with the latest version it knows, in the words of that
/// one and of the first.
fn introduction() -> Value {
    let elicitation = json!({"form": {}, "url": {}});
    json!({
        "protocolVersion": 2,
        "info": {"name": "t3-code", "version": "0.0.0"},
        "capabilities": {"elicitation": elicitation},
        "clientCapabilities": {
            "fs": {"readTextFile": false, "writeTextFile": false},
            "terminal": false,
            "session": {"notices": {}, "compaction": {}},
            "plan": {},
            "elicitation": elicitation,
        },
        "clientInfo": {"name": "t3-code", "version": "0.0.0"},
    })
}

/// Starts `rune acp` as such an application does.
fn application(root: &Path, provider: &ScriptedProvider) -> Editor {
    let mut command = rune(root, &provider.base_url());
    command.current_dir(root).arg("acp");
    let editor = Editor::introduced(command, &introduction());
    // It goes on in the words of the version it is answered.
    assert_eq!(editor.welcome["protocolVersion"], 1);
    assert!(editor.welcome.get("agentInfo").is_some());
    assert!(editor.welcome.get("info").is_none());
    editor
}

/// Names a file or folder as the server was told it.
fn native(path: &Path) -> String {
    path.to_str().expect("text").to_owned()
}

/// The option of this category among the ones a session has.
fn option<'a>(state: &'a Value, category: &str) -> &'a Value {
    state["configOptions"]
        .as_array()
        .expect("options")
        .iter()
        .find(|option| option["category"] == category)
        .unwrap_or_else(|| panic!("no {category}: {state}"))
}

fn choose(editor: &mut Editor, id: u64, session: &Value, option: &str, value: &str) -> Value {
    let params = json!({"sessionId": session, "configId": option, "value": value});
    editor.call(id, "session/set_config_option", &params)
}

/// The look an application takes at an agent before it offers it: a session it
/// opens to read the models and options, and removes again.
#[test]
fn an_application_that_only_looks_leaves_no_session_behind() {
    let root = tempfile::tempdir().expect("temporary directory");
    let provider = ScriptedProvider::start(Vec::new());
    let mut app = application(root.path(), &provider);
    let abilities = &app.welcome["agentCapabilities"]["sessionCapabilities"];
    for name in ["list", "resume", "close", "delete", "additionalDirectories"] {
        assert!(abilities[name].is_object(), "{name}: {abilities}");
    }
    let params = json!({"cwd": root.path(), "mcpServers": []});
    let opened = app.call(2, "session/new", &params);
    let session = opened["sessionId"].clone();
    let model = option(&opened, "model")["currentValue"].clone();
    assert_eq!(model, "fixture-model");
    assert_eq!(option(&opened, "thought_level")["currentValue"], "auto");
    assert_eq!(option(&opened, "mode")["currentValue"], "auto");
    assert_eq!(opened["modes"]["currentModeId"], "auto");
    choose(&mut app, 3, &session, "model", "fixture-model");
    let listed = app.call(4, "session/list", &json!({"cwd": root.path()}));
    assert_eq!(listed["sessions"][0]["sessionId"], session);
    app.call(5, "session/delete", &json!({"sessionId": session}));
    // Once more is no error, as the protocol asks.
    app.call(6, "session/delete", &json!({"sessionId": session}));
    let listed = app.call(7, "session/list", &json!({"cwd": root.path()}));
    assert_eq!(listed["sessions"], json!([]));
    let kept = std::fs::read_dir(root.path().join("state/sessions")).expect("sessions");
    assert_eq!(kept.count(), 0);
    assert_eq!(provider.request_count(), 0);
}

/// An application has an agent write titles and commit messages, in an empty
/// folder, and reads the whole answer as the text.
#[test]
fn what_an_application_has_written_for_it_is_the_answer_alone() {
    let root = tempfile::tempdir().expect("temporary directory");
    let folder = root.path().join("empty");
    std::fs::create_dir_all(folder.join(".rune")).expect("folder");
    // Something there is a notice about when the session opens.
    std::fs::write(
        folder.join(".rune/hooks.toml"),
        "[[hooks]]\nevent = 'turn_end'\nname = 'h'\nargv = ['nothing-by-this-name']\n",
    )
    .expect("hooks");
    let provider = ScriptedProvider::start(vec![Turn::text(r#"{"title":"Fix the parser"}"#)]);
    let mut app = application(root.path(), &provider);
    let session = app.open(&folder);
    let ended = app.say(3, &session, "Name this conversation.");
    assert_eq!(ended["stopReason"], "end_turn");
    assert_eq!(
        app.text("agent_message_chunk"),
        r#"{"title":"Fix the parser"}"#
    );
    let notice = last(&app, "notice");
    let title = notice["title"].as_str().expect("a title");
    assert!(title.contains("are not approved"), "{notice}");
    assert_eq!(notice["severity"], "info");
    app.call(4, "session/delete", &json!({"sessionId": session}));
}

/// Another application shows the history the server sends it, names the message it
/// sends, and closes the session before it ends the process.
#[test]
fn a_loaded_conversation_names_what_was_read_and_run() {
    let root = tempfile::tempdir().expect("temporary directory");
    std::fs::write(
        root.path().join("a.txt"),
        "text
",
    )
    .expect("file");
    let provider = ScriptedProvider::start(vec![
        Turn::call("read", "read_file", r#"{"path":"a.txt","start_line":1}"#),
        Turn::call("run", "shell", r#"{"action":"run","command":"echo hi"}"#),
        Turn::text("done"),
    ]);
    let config = "permission_mode = 'full-access'
";
    let mut app = Editor::start(root.path(), &provider, config);
    let session = app.open(root.path());
    let params = json!({
        "sessionId": session,
        "messageId": "5b0fcd6a-6b0e-4d7f-8e0a-0a4b8f6f2a11",
        "prompt": [{"type": "text", "text": "Read it."}],
    });
    app.call(3, "session/prompt", &params);
    app.call(4, "session/close", &json!({"sessionId": session}));
    drop(app);

    let mut app = Editor::start(root.path(), &provider, config);
    app.load(&session, root.path());
    let shown: Vec<&Value> = app
        .updates
        .iter()
        .filter(|update| update["sessionUpdate"] == "tool_call")
        .collect();
    assert_eq!(shown[0]["title"], "Reading a.txt");
    let file = native(&root.path().join("a.txt"));
    assert_eq!(shown[0]["locations"], json!([{"path": file, "line": 1}]));
    assert_eq!(shown[1]["title"], "Running echo hi");
    assert_eq!(app.text("user_message_chunk"), "Read it.");
    assert_eq!(app.text("agent_message_chunk"), "done");
}

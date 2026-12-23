//! Reasoning goes back to the provider that wrote it and to no other, also
//! when the conversation was read back from its log.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

#[path = "support/editor.rs"]
mod editor;
mod support;
use editor::Editor;
use support::CommandExt as _;

use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use rune_testkit::routes::{Asked, Reply, RouteServer};
use serde_json::{Value, json};

const CLAUDE: &str = "claude-opus-5-5";
const GPT: &str = "gpt-6.1-sol";
/// A model of a third provider, which speaks as the second one does.
const OTHER: &str = "other";

/// What only Claude may be sent back, and what only the other may.
const SIGNED: &str = "SIGNED-BY-CLAUDE";
const ENCRYPTED: &str = "ENCRYPTED-BY-GPT";

const SUMMARY: &str = "## Goal\n- talk\n## Constraints\n- none\n## Decisions\n- none\n## State\n### Done\n- talked\n### In progress\n- none\n### Blocked\n- none\n## Next steps\n- talk\n## Files that matter\n- none\n## Facts to keep\n- none";

/// The call a prompt asks for: to start a child, or to go on with it.
fn child_call(asked: &Asked) -> Option<Value> {
    let body = asked.json();
    let last = body["messages"].as_array().or(body["input"].as_array())?;
    let last = last.last()?;
    let said = last["content"].to_string();
    if last["role"] != "user" || said.contains("tool_result") {
        None
    } else if said.contains("begin") {
        Some(json!({"action": "run", "task": "CHILD look"}))
    } else if said.contains("go on") {
        Some(json!({"action": "run", "task": "CHILD more", "continue": "child-1"}))
    } else {
        None
    }
}

/// Both providers at one address. Each answers with reasoning of its own and a
/// text that names it.
fn providers() -> RouteServer {
    RouteServer::start(|asked| match (asked.path.as_str(), child_call(asked)) {
        ("/v1/messages", Some(call)) => Reply::events(&[
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 10}}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {
                "type": "tool_use", "id": "toolu_1", "name": "subagent", "input": {}}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {
                "type": "input_json_delta", "partial_json": call.to_string()}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"},
                   "usage": {"output_tokens": 5}}),
            json!({"type": "message_stop"}),
        ]),
        ("/v1/responses", Some(call)) => Reply::events(&[
            json!({"type": "response.output_item.added", "output_index": 0, "item": {
                "type": "function_call", "id": "fc_1", "call_id": "call_1",
                "name": "subagent", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1",
                   "output_index": 0, "delta": call.to_string()}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": {
                "type": "function_call", "id": "fc_1", "call_id": "call_1",
                "name": "subagent", "arguments": call.to_string()}}),
            json!({"type": "response.completed", "response": {
                "status": "completed", "output": [],
                "usage": {"input_tokens": 10, "output_tokens": 5}}}),
        ]),
        ("/v1/messages", None) => Reply::events(&[
            json!({"type": "message_start", "message": {
                "id": "m", "role": "assistant", "content": [], "model": CLAUDE,
                "usage": {"input_tokens": 10, "output_tokens": 1}}}),
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "thinking_delta", "thinking": "THOUGHT"}}),
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "signature_delta", "signature": SIGNED}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1,
                   "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 1,
            "delta": {"type": "text_delta", "text": if is_summary(asked) {
                SUMMARY
            } else {
                "Answered by Claude."
            }}}),
            json!({"type": "content_block_stop", "index": 1}),
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
                   "usage": {"output_tokens": 5}}),
            json!({"type": "message_stop"}),
        ]),
        ("/v1/responses", None) => Reply::events(&[
            json!({"type": "response.output_item.done", "output_index": 0, "item": {
                "type": "reasoning", "id": "rs_1", "summary": [],
                "encrypted_content": ENCRYPTED}}),
            json!({"type": "response.output_text.delta", "delta": "Answered by GPT."}),
            json!({"type": "response.completed", "response": {
                "status": "completed", "output": [],
                "usage": {"input_tokens": 10, "output_tokens": 5}}}),
        ]),
        _ => Reply::missing(),
    })
}

fn is_summary(asked: &Asked) -> bool {
    asked
        .body
        .contains("Reply with text only and call no tools")
}

/// A profile connected to both, with Claude in use.
struct Home {
    root: tempfile::TempDir,
}

impl Home {
    fn new(server: &RouteServer) -> Self {
        let root = tempfile::tempdir().expect("root");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))
                .expect("private profile");
        }
        std::fs::create_dir(root.path().join("project")).expect("project");
        let known = |model: &str| {
            let version = if model == CLAUDE { "" } else { "/v1" };
            json!({
                "base_url": format!("{}{version}", server.address()),
                "anonymous": true,
                "models": [{"id": model, "context_window": 200_000}],
            })
        };
        let connections = json!({"version": 1, "providers": {
            "anthropic": known(CLAUDE), "openai": known(GPT), "responses": known(OTHER),
        }});
        let state = camino::Utf8PathBuf::from_path_buf(root.path().join("state")).expect("utf8");
        rune_core::paths::create_dir_private(&state).expect("state");
        rune_core::paths::write_private(&state.join("connections.json"), &connections.to_string())
            .expect("connections");
        rune_core::paths::write_private(
            &state.with_file_name("config.toml"),
            &format!(
                "provider = 'anthropic'\nbase_url = '{}'\nanonymous = true\n\
                 [models.anthropic]\nid = '{CLAUDE}'\ncontext_window = 200000\n\
                 [models.openai]\nid = '{GPT}'\ncontext_window = 200000\n",
                server.address()
            ),
        )
        .expect("configuration");
        Self { root }
    }

    fn command(&self) -> Command {
        let root = self.root.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_rune"));
        command
            .isolated_env()
            .env("HOME", root)
            .env("RUNE_HOME", root.join("state"))
            .env("RUNE_CONFIG", root.join("config.toml"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("RUNE_ALLOW_UNSANDBOXED", "1")
            // The names are those of real providers, which no test may reach.
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .current_dir(root.join("project"));
        command
    }

    fn ask(&self, args: &[&str]) {
        let output = self.command().arg("ask").args(args).output().expect("ask");
        assert!(output.status.success(), "{args:?}: {output:?}");
    }

    /// Types these lines into a session started with `args`.
    fn session(&self, args: &[&str], lines: &str) -> String {
        let mut child = self
            .command()
            .arg("--accessible")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("rune");
        // Typed beside the reading, since each fills its pipe for the other.
        let mut input = child.stdin.take().expect("input");
        let lines = lines.to_owned();
        let typed = std::thread::spawn(move || input.write_all(lines.as_bytes()));
        let output = child.wait_with_output().expect("output");
        typed.join().expect("typing").expect("typed");
        [output.stdout, output.stderr]
            .map(|shown| String::from_utf8_lossy(&shown).into_owned())
            .concat()
    }

    /// The folder of each saved session.
    fn sessions(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.root.path().join("state/sessions"))
            .expect("sessions")
            .map(|entry| entry.expect("session").path())
            .collect()
    }

    /// The id of the only session.
    fn only(&self) -> String {
        let sessions = self.sessions();
        assert_eq!(sessions.len(), 1, "{sessions:?}");
        sessions[0]
            .file_name()
            .and_then(|name| name.to_str())
            .expect("id")
            .to_owned()
    }

    /// Makes every session look as one that an earlier version wrote: no answer
    /// says who wrote it.
    fn age(&self) {
        for session in self.sessions() {
            let log = session.join("events.jsonl");
            let mut aged = String::new();
            for line in std::fs::read_to_string(&log).expect("log").lines() {
                let mut frame: Value = serde_json::from_str(line).expect("frame");
                if let Some(text) = frame["message"].as_str()
                    && frame["kind"] == "assistant_content"
                {
                    let mut message: Value = serde_json::from_str(text).expect("message");
                    let fields = message.as_object_mut().expect("fields");
                    fields.remove("origin");
                    frame["message"] = json!(message.to_string());
                }
                aged.push_str(&frame.to_string());
                aged.push('\n');
            }
            std::fs::write(&log, aged).expect("aged log");
            let prefix = session.join("prefix.json");
            if let Ok(text) = std::fs::read_to_string(&prefix) {
                let mut saved: Value = serde_json::from_str(&text).expect("prefix");
                saved.as_object_mut().expect("fields").remove("unnamed_by");
                std::fs::write(&prefix, saved.to_string()).expect("aged prefix");
            }
        }
    }
}

/// The requests one of the two was sent for an answer.
fn sent(server: &RouteServer, path: &str) -> Vec<Asked> {
    server
        .asked()
        .into_iter()
        .filter(|asked| asked.path == path)
        .collect()
}

fn to_claude(server: &RouteServer) -> Vec<Asked> {
    sent(server, "/v1/messages")
}

fn to_gpt(server: &RouteServer) -> Vec<Asked> {
    sent(server, "/v1/responses")
}

/// The other provider reads what was said and nothing of what was thought.
fn assert_moved(asked: &Asked, said: &str, private: &str) {
    assert!(asked.body.contains(said), "{}", asked.body);
    assert!(!asked.body.contains(private), "{}", asked.body);
}

const TO_GPT: [&str; 4] = ["--provider", "openai", "--model", GPT];
const TO_CLAUDE: [&str; 4] = ["--provider", "anthropic", "--model", CLAUDE];

#[test]
fn a_run_that_goes_on_elsewhere_leaves_the_reasoning_behind() {
    let server = providers();
    let home = Home::new(&server);
    home.ask(&["first"]);
    let id = home.only();
    home.ask(&[&["--resume", &id, "second"][..], &TO_GPT].concat());
    assert_moved(&to_gpt(&server)[0], "Answered by Claude.", SIGNED);
    // And back: each gets its own and not the other's.
    home.ask(&[&["--resume", &id, "third"][..], &TO_CLAUDE].concat());
    let back = &to_claude(&server)[1];
    assert_moved(back, "Answered by GPT.", ENCRYPTED);
    assert!(back.body.contains(SIGNED), "{}", back.body);
    home.ask(&[&["--resume", &id, "fourth"][..], &TO_GPT].concat());
    let again = &to_gpt(&server)[1];
    assert_moved(again, "Answered by Claude.", SIGNED);
    assert!(again.body.contains(ENCRYPTED), "{}", again.body);
}

#[test]
fn a_session_read_back_from_its_log_leaves_the_reasoning_behind() {
    let model = format!("/model {GPT}");
    // Resumed and then moved.
    let server = providers();
    let home = Home::new(&server);
    home.session(&[], "first\n/quit\n");
    let id = home.only();
    let shown = home.session(&["resume", &id], &format!("{model}\nsecond\n/quit\n"));
    assert_eq!(to_gpt(&server).len(), 1, "{shown}");
    assert_moved(&to_gpt(&server)[0], "Answered by Claude.", SIGNED);

    // Moved, and then built again from the log.
    for (again, args) in [
        ("/rewind 1 conversation", false),
        ("/fork\n/new\n/resume ", true),
    ] {
        let server = providers();
        let home = Home::new(&server);
        home.session(&[], "first\n/quit\n");
        let id = home.only();
        let again = if args {
            format!("{again}{id}")
        } else {
            again.to_owned()
        };
        let shown = home.session(
            &["resume", &id],
            &format!("{model}\nsecond\n{again}\nthird\n/quit\n"),
        );
        let there = to_gpt(&server);
        assert_eq!(there.len(), 2, "{again}: {shown}");
        assert_moved(&there[1], "Answered by Claude.", SIGNED);
    }
}

#[test]
fn an_editor_session_opened_again_leaves_the_reasoning_behind() {
    let server = providers();
    let home = Home::new(&server);
    let project = home.root.path().join("project");
    let open = || {
        let mut command = home.command();
        command.arg("acp");
        Editor::over(command)
    };
    let mut editor = open();
    let session = editor.open(&project);
    editor.say(3, &session, "first");
    drop(editor);

    let mut editor = open();
    editor.load(&session, &project);
    editor.say(3, &session, "second");
    let here = &to_claude(&server)[1];
    assert!(here.body.contains(SIGNED), "{}", here.body);
    let choice = json!({
        "sessionId": session, "configId": "model", "value": format!("openai::{GPT}"),
    });
    editor.call(4, "session/set_config_option", &choice);
    editor.say(5, &session, "third");
    assert_moved(&to_gpt(&server)[0], "Answered by Claude.", SIGNED);
}

#[test]
fn a_log_of_an_earlier_version_goes_on_with_its_provider_alone() {
    let here = |server: &RouteServer, private: &str, path: &str| {
        let last = sent(server, path).pop().expect("a request");
        assert!(last.body.contains(private), "{}", last.body);
    };
    // The terminal saves which provider a session was on, a run did not.
    for terminal in [true, false] {
        let start = |home: &Home, provider: &[&str]| {
            if terminal {
                home.session(provider, "first\n/quit\n");
            } else {
                home.ask(&[provider, &["first"]].concat());
                std::fs::remove_file(home.sessions()[0].join("prefix.json")).expect("prefix");
            }
            home.age();
            home.only()
        };
        let server = providers();
        let home = Home::new(&server);
        let id = start(&home, &[]);
        home.ask(&["--resume", &id, "second"]);
        here(&server, SIGNED, "/v1/messages");
        home.ask(&[&["--resume", &id, "third"][..], &TO_GPT].concat());
        assert_moved(&to_gpt(&server)[0], "Answered by Claude.", SIGNED);
        // Having been elsewhere, it still knows whose the old answers are.
        home.ask(&[&["--resume", &id, "fourth"][..], &TO_GPT].concat());
        assert_moved(&to_gpt(&server)[1], "Answered by Claude.", SIGNED);

        let server = providers();
        let home = Home::new(&server);
        let id = start(&home, &TO_GPT);
        if terminal {
            home.ask(&[&["--resume", &id, "second"][..], &TO_GPT].concat());
            here(&server, ENCRYPTED, "/v1/responses");
        }
        home.ask(&[&["--resume", &id, "third"][..], &TO_CLAUDE].concat());
        assert_moved(&to_claude(&server)[0], "Answered by GPT.", ENCRYPTED);
    }
}

/// Another model of the same dialect, which the log of an earlier version does
/// not tell apart by the shape of the reasoning.
#[test]
fn an_earlier_log_is_not_mistaken_for_the_provider_it_went_on_with() {
    let server = providers();
    let home = Home::new(&server);
    home.session(&TO_GPT, "first\n/quit\n");
    home.age();
    let id = home.only();
    let to_other = ["--provider", "responses", "--model", OTHER];
    // The second time the session was saved by the other one.
    for prompt in ["second", "third"] {
        home.ask(&[&["--resume", &id, prompt][..], &to_other].concat());
        let last = to_gpt(&server).pop().expect("a request");
        assert_eq!(last.json()["model"], OTHER);
        let answers = last.json()["input"]
            .as_array()
            .expect("input")
            .iter()
            .filter(|item| item["type"] == "reasoning")
            .count();
        assert_eq!(answers, usize::from(prompt == "third"), "{}", last.body);
    }
    // The branch of a rewind keeps what is known.
    let shown = home.session(
        &[&["resume", &id][..], &TO_GPT].concat(),
        "/rewind 2 conversation\nagain\n/quit\n",
    );
    let last = to_gpt(&server).pop().expect("a request");
    assert_eq!(last.json()["model"], GPT, "{shown}");
    assert!(last.body.contains(ENCRYPTED), "{}", last.body);
}

#[test]
fn a_shortened_conversation_leaves_the_reasoning_behind() {
    let server = providers();
    let home = Home::new(&server);
    let words = "some words ".repeat(12_000);
    let lines = ["one", "two", "three"].map(|line| format!("{line} {words}\n"));
    let shown = home.session(&[], &(lines.concat() + "four\n/compact\n/quit\n"));
    assert!(to_claude(&server).iter().any(is_summary), "{shown}");
    let id = home.only();
    home.ask(&["--resume", &id, "five"]);
    home.ask(&[&["--resume", &id, "six"][..], &TO_GPT].concat());
    let there = &to_gpt(&server)[0];
    assert!(there.body.contains("conversation-checkpoint"), "{shown}");
    assert_moved(there, "Answered by Claude.", SIGNED);
}

#[test]
fn a_child_that_goes_on_elsewhere_leaves_the_reasoning_behind() {
    let server = providers();
    let home = Home::new(&server);
    let mut command = home.command();
    command.arg("acp");
    let mut editor = Editor::over(command);
    let session = editor.open(&home.root.path().join("project"));
    editor.say(3, &session, "begin");
    let choice = json!({
        "sessionId": session, "configId": "model", "value": format!("openai::{GPT}"),
    });
    editor.call(4, "session/set_config_option", &choice);
    editor.say(5, &session, "go on");
    let child = to_gpt(&server)
        .into_iter()
        .find(|asked| asked.body.contains("\"CHILD more"))
        .expect("the child went on");
    assert!(child.body.contains("CHILD look"), "{}", child.body);
    assert_moved(&child, "Answered by Claude.", SIGNED);
}

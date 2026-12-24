//! Children of an editor session: they change files in copies, go on with another
//! task and work in the background as those of the terminal do.

#![allow(clippy::expect_used, clippy::indexing_slicing, clippy::panic)]

#[path = "support/editor.rs"]
mod editor;
mod support;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use editor::Editor;
use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::{Value, json};

fn git(folder: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .args(args)
        .current_dir(folder)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", folder.join("no-such-config"))
        .output()
        .expect("git runs");
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

/// A project under `root` with one committed file.
fn project(root: &Path, name: &str) -> PathBuf {
    let folder = root.join(name);
    std::fs::create_dir_all(&folder).expect("folder");
    git(&folder, &["init", "-q"]);
    std::fs::write(folder.join(".gitignore"), "target/\n").expect("file");
    std::fs::write(folder.join("one.dat"), "one\n").expect("file");
    git(&folder, &["add", "-A"]);
    git(&folder, &["commit", "-qm", "init"]);
    folder
}

fn read(folder: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(folder.join(name)).ok()
}

fn start(id: &str, mut arguments: Value) -> Turn {
    arguments["action"] = json!("run");
    Turn::call(id, "subagent", &arguments.to_string())
}

/// A reply to the child whose task starts with `key`; the parent holds the task
/// escaped.
fn child(key: &str, turn: Turn) -> Turn {
    Turn {
        match_text: Some(format!(":\"{key}")),
        ..turn
    }
}

fn edits(old: &str, new: &str) -> Turn {
    let edit = json!({"path": "one.dat", "old_string": old, "new_string": new});
    Turn::call("c", "edit_file", &edit.to_string())
}

fn shell(command: &str) -> Turn {
    let run = json!({"action": "run", "command": command});
    Turn::call("c", "shell", &run.to_string())
}

fn bodies(provider: &ScriptedProvider) -> Vec<Value> {
    provider
        .requests()
        .iter()
        .map(|request| serde_json::from_str(&request.body).expect("a JSON body"))
        .collect()
}

/// The last result the model was given for a call.
fn result(provider: &ScriptedProvider, id: &str) -> String {
    bodies(provider)
        .iter()
        .rev()
        .filter_map(|body| body["messages"].as_array())
        .flatten()
        .find(|message| message["tool_call_id"] == id)
        .and_then(|message| message["content"].as_str())
        .unwrap_or_else(|| panic!("no result for {id}"))
        .to_owned()
}

const FREE: [&str; 4] = [
    "--permission-mode",
    "full-access",
    "--allow-unsandboxed",
    "acp",
];

#[test]
fn an_editor_is_asked_for_a_child_by_name_and_undo_takes_its_changes_back() {
    let root = tempfile::tempdir().expect("root");
    let folder = project(root.path(), "work");
    let provider = ScriptedProvider::start(vec![
        start("start", json!({"task": "ALPHA change", "write": true})),
        child("ALPHA", edits("one", "by the child")),
        child("ALPHA", Turn::text("changed")),
        child("ALPHA", Turn::text("changed")),
        Turn::text("done"),
        Turn::text("nothing checks it"),
    ]);
    let rules = "[[permission.rules]]\ntool = \"edit_file\"\nmatch = \"one.dat\"\n\
                 decision = \"ask\"\n";
    let args = ["--permission-mode", "ask", "acp"];
    let mut editor = Editor::start_args(root.path(), &provider, rules, &[], &args);
    let session = editor.open(&folder);
    let answer = editor.say(3, &session, "go");
    let told = result(&provider, "start");
    assert!(
        told.contains("in the project now. 1 file: one.dat."),
        "{told}"
    );
    assert_eq!(read(&folder, "one.dat").as_deref(), Some("by the child\n"));

    let edit = editor
        .permissions
        .iter()
        .find(|asked| asked["toolCall"]["kind"] == "edit")
        .unwrap_or_else(|| panic!("{:?}", editor.asked));
    let title = edit["toolCall"]["title"].as_str().expect("title");
    assert!(title.starts_with("Agent child-1: "), "{title}");
    let diff = &edit["toolCall"]["content"][0];
    assert_eq!(diff["newText"], "by the child", "{edit}");
    // The file it would change is the one in the copy.
    assert!(
        diff["path"].as_str().expect("path").contains("copies"),
        "{edit}"
    );
    // What came back is what the turn's result rests on.
    let facts = &answer["_meta"]["rune"];
    assert_eq!(facts["verification"], "unverified", "{answer}");
    assert_eq!(
        facts["verification_facts"]["unchecked_files"],
        json!(["one.dat"]),
        "{answer}"
    );

    editor.say(4, &session, "/undo");
    assert_eq!(read(&folder, "one.dat").as_deref(), Some("one\n"));
}

#[test]
fn a_background_result_reaches_its_own_session_while_another_goes_on() {
    let root = tempfile::tempdir().expect("root");
    let (first, second) = (
        project(root.path(), "first"),
        project(root.path(), "second"),
    );
    let on = |text: &str, turn: Turn| Turn {
        match_text: Some(text.to_owned()),
        ..turn
    };
    let provider = ScriptedProvider::start(vec![
        on(
            "FIRST-PROMPT",
            start(
                "start",
                json!({"task": "ALPHA change", "write": true, "background": true}),
            ),
        ),
        child("ALPHA", edits("one", "by the child")),
        child(
            "ALPHA",
            shell(
                "mkdir -p target && touch target/begun && until [ -f target/go ]; do sleep 0.1; done",
            ),
        ),
        child("ALPHA", Turn::text("ALPHA-ANSWER")),
        on("FIRST-PROMPT", Turn::text("waiting for it")),
        on("SECOND-PROMPT", Turn::text("second done")),
        on("FIRST-PROMPT", Turn::text("first done")),
        on("FIRST-PROMPT", Turn::text("nothing checks it")),
    ]);
    let mut editor = Editor::start_args(root.path(), &provider, "", &[], &FREE);
    let (one, two) = (editor.open(&first), editor.open(&second));
    editor.send(&json!({
        "jsonrpc": "2.0", "id": 10, "method": "session/prompt",
        "params": {"sessionId": one, "prompt": [{"type": "text", "text": "FIRST-PROMPT"}]},
    }));
    let copies = root.path().join("data/rune/copies");
    let started = std::time::Instant::now();
    let copy = loop {
        let begun = std::fs::read_dir(&copies)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path().join("files"))
            .find(|files| files.join("target/begun").exists());
        if let Some(copy) = begun {
            break copy;
        }
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the child never began"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    // The other session answers while the first waits for its child.
    let answer = editor.say(11, &two, "SECOND-PROMPT");
    assert_eq!(answer["stopReason"], "end_turn", "{answer}");
    assert_eq!(read(&first, "one.dat").as_deref(), Some("one\n"));
    std::fs::write(copy.join("target/go"), "").expect("go");
    let answer = editor.answer_of(10);
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
    assert_eq!(read(&first, "one.dat").as_deref(), Some("by the child\n"));
    assert_eq!(read(&second, "one.dat").as_deref(), Some("one\n"));
    for body in bodies(&provider) {
        let text = body.to_string();
        assert!(
            !(text.contains("SECOND-PROMPT") && text.contains("ALPHA")),
            "{text}"
        );
    }
    let all: String = bodies(&provider).iter().map(ToString::to_string).collect();
    assert!(all.contains("child_result name="), "{all}");
}

#[test]
fn a_child_goes_on_in_a_later_prompt_of_the_same_session_only() {
    let root = tempfile::tempdir().expect("root");
    let folder = project(root.path(), "work");
    let go_on = || start("more", json!({"task": "MORE of it", "continue": "child-1"}));
    let provider = ScriptedProvider::start(vec![
        start("start", json!({"task": "ALPHA look"})),
        child("ALPHA", Turn::text("ALPHA-ANSWER")),
        Turn::text("done"),
        go_on(),
        child("MORE", Turn::text("MORE-ANSWER")),
        Turn::text("done"),
        go_on(),
        Turn::text("done"),
    ]);
    let mut editor = Editor::start_args(root.path(), &provider, "", &[], &FREE);
    let session = editor.open(&folder);
    editor.say(3, &session, "go");
    editor.say(4, &session, "go on");
    assert_eq!(result(&provider, "more"), "child child-1: MORE-ANSWER");
    let asked = bodies(&provider)
        .into_iter()
        .map(|body| body.to_string())
        .find(|body| body.contains(":\"MORE of it"))
        .expect("the second task");
    assert!(asked.contains("ALPHA-ANSWER"), "{asked}");

    let other = editor.open(&folder);
    editor.say(5, &other, "go on");
    let told = result(&provider, "more");
    assert!(
        told.contains("no child `child-1` can be continued"),
        "{told}"
    );
}

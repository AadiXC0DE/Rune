//! An editor session has what a session in the terminal has in that folder.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

#[path = "support/editor.rs"]
mod editor;
mod support;
use editor::{Editor, rune};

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
    // Nothing ran in the folder the server was started in.
    let answer = editor.call(5, "session/list", &json!({}));
    assert_eq!(answer["sessions"], json!([]));
}

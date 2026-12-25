//! A `deny` rule someone wrote holds in `full-access` too, wherever a call
//! comes from.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

#[path = "support/editor.rs"]
mod editor;
mod support;
use editor::{Editor, rune};

use std::io::Write as _;
use std::path::PathBuf;
use std::process::Stdio;

use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::{Value, json};

/// The user's own rules: one refusal for a command, one question.
const USER: &str = "permission_mode = 'full-access'\n\
    [[permission.rules]]\ntool = 'shell'\nmatch = 'echo *'\ndecision = 'deny'\n\
    [[permission.rules]]\ntool = 'shell'\nmatch = 'mkdir *'\ndecision = 'ask'\n";

/// The project's: refusals for files.
const PROJECT: &str = "[[permission.rules]]\ntool = 'write_file'\nmatch = 'kept*'\n\
    decision = 'deny'\n\
    [[permission.rules]]\ntool = 'read_file'\nmatch = 'secret.txt'\ndecision = 'deny'\n";

struct Fixture(tempfile::TempDir);

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("temporary directory");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))
                .expect("private profile");
        }
        let fixture = Self(root);
        std::fs::create_dir(fixture.path("project")).expect("project");
        std::fs::write(fixture.path("config.toml"), USER).expect("user file");
        std::fs::write(fixture.path("project/.rune.toml"), PROJECT).expect("project file");
        std::fs::write(fixture.path("project/secret.txt"), "the hidden words\n").expect("file");
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    /// Runs `rune` in the project, with these lines typed into it.
    fn run(&self, provider: &ScriptedProvider, args: &[&str], typed: &str) -> String {
        let mut child = rune(self.0.path(), &provider.base_url())
            .current_dir(self.path("project"))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("rune");
        // One that reads nothing may be gone already.
        let _ = child
            .stdin
            .take()
            .expect("input")
            .write_all(typed.as_bytes());
        let output = child.wait_with_output().expect("output");
        [output.stdout, output.stderr]
            .map(|shown| String::from_utf8_lossy(&shown).into_owned())
            .concat()
    }
}

fn shell(id: &str, command: &str) -> Turn {
    Turn::call(id, "shell", &json!({"command": command}).to_string())
}

/// Every tool result the model was sent in its last request.
fn results(provider: &ScriptedProvider) -> Vec<String> {
    let requests = provider.requests();
    let body: Value =
        serde_json::from_str(&requests.last().expect("a request").body).expect("request body");
    body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].to_string())
        .collect()
}

#[test]
fn a_run_with_full_access_holds_to_the_denials_of_the_user_and_the_project() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::start(vec![
        shell("one", "echo x > ran.txt"),
        shell("two", "cd . && echo x > ran.txt"),
        Turn::call(
            "three",
            "write_file",
            r#"{"path":"kept.txt","content":"new"}"#,
        ),
        // A question does not interrupt this mode, and no rule is about this.
        shell("four", "mkdir made"),
        Turn::call(
            "five",
            "write_file",
            r#"{"path":"free.txt","content":"new"}"#,
        ),
        // Once more when it is reminded that nothing checked its change.
        Turn::text("done"),
        Turn::text("done"),
    ]);
    let shown = fixture.run(&provider, &["ask", "Go."], "");
    let results = results(&provider);
    assert_eq!(results.len(), 5, "{shown}");
    assert!(!fixture.path("project/ran.txt").exists(), "{results:?}");
    assert!(!fixture.path("project/kept.txt").exists(), "{results:?}");
    assert!(fixture.path("project/made").is_dir(), "{results:?}");
    assert!(fixture.path("project/free.txt").exists(), "{results:?}");
    assert!(results[0].contains("echo *"), "{results:?}");

    // The model hears of them before it tries.
    let first = &provider.requests()[0].body;
    for stated in [
        "The user's rules refuse these calls",
        "- shell: `echo *`",
        "- write_file: `kept*`",
    ] {
        assert!(first.contains(stated), "{stated} is not in {first}");
    }
}

#[test]
fn a_child_of_a_full_access_run_holds_to_them_too() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::start(vec![
        Turn::call("start", "subagent", r#"{"action":"run","task":"Read it."}"#),
        Turn::call("read", "read_file", r#"{"path":"secret.txt"}"#),
        Turn::text("It is refused."),
        Turn::text("done"),
    ]);
    fixture.run(&provider, &["ask", "Go."], "");
    let requests = provider.requests();
    assert_eq!(requests.len(), 4);
    for request in requests {
        assert!(
            !request.body.contains("the hidden words"),
            "{}",
            request.body
        );
    }
}

#[test]
fn an_editor_session_in_full_access_holds_to_them_too() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::start(vec![
        shell("one", "echo x > ran.txt"),
        shell("two", "mkdir made"),
        Turn::text("done"),
    ]);
    let mut editor = Editor::start(fixture.0.path(), &provider, USER);
    let session = editor.open(&fixture.path("project"));
    editor.prompt(3, &session);
    let results = results(&provider);
    assert!(editor.asked.is_empty(), "{:?}", editor.asked);
    assert!(!fixture.path("project/ran.txt").exists(), "{results:?}");
    assert!(fixture.path("project/made").is_dir(), "{results:?}");
}

#[test]
fn a_command_typed_in_a_full_access_session_holds_to_them_too() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::start(Vec::new());
    let shown = fixture.run(
        &provider,
        &["--accessible"],
        "!echo x > ran.txt\n!mkdir made\n/quit\n",
    );
    assert!(!fixture.path("project/ran.txt").exists(), "{shown}");
    assert!(fixture.path("project/made").is_dir(), "{shown}");
}

#[test]
fn the_explanation_says_what_full_access_does_with_a_rule() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::start(Vec::new());
    for (action, answer) in [
        ("shell:echo x", "refused (deny: matched `shell echo *`"),
        ("write_file:kept.txt", "refused (deny: matched"),
        ("shell:mkdir made", "allowed"),
        ("shell:rm -rf made", "allowed"),
    ] {
        let shown = fixture.run(&provider, &["permissions", "--explain", action], "");
        assert!(shown.contains(answer), "{action}: {shown}");
    }
}

#[test]
fn a_tool_an_editor_brings_is_held_to_them_as_well() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::start(vec![
        Turn::call("one", "close_ticket", "{}"),
        Turn::text("It is refused."),
    ]);
    let rule = "[[permission.rules]]\ntool = 'close_ticket'\nmatch = '*'\ndecision = 'deny'\n";
    let mut editor = Editor::start(fixture.0.path(), &provider, rule);
    let tools = json!([{"name": "close_ticket", "description": "Closes a ticket."}]);
    let opened = editor.call(
        2,
        "session/new",
        &json!({
            "cwd": fixture.path("project"),
            "mcpServers": [],
            "_meta": {"rune": {"tools": tools}},
        }),
    );
    editor.prompt(3, &opened["sessionId"]);
    let results = results(&provider);
    assert!(results[0].contains("close_ticket *"), "{results:?}");
}

/// A file that a rule denies to every tool.
const KEPT: &str = "[[permission.rules]]\ntool = \"*\"\nmatch = \".env*\"\ndecision = \"deny\"\n\
                    [[permission.rules]]\ntool = \"*\"\nmatch = \".env.example\"\ndecision = \"allow\"\n";

#[test]
fn a_file_that_is_denied_to_every_tool_is_in_no_search_and_no_command() {
    let fixture = Fixture::new();
    for (file, text) in [
        (".env", "WORD = needle-kept\n"),
        (".env.example", "WORD = needle-shown\n"),
        ("plain.txt", "needle-plain\n"),
    ] {
        std::fs::write(fixture.path("project").join(file), text).expect("file");
    }
    let git = |arguments: &[&str]| {
        let mut command = std::process::Command::new("git");
        command
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
            .args(arguments)
            .current_dir(fixture.path("project"));
        assert!(command.output().expect("git").status.success());
    };
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "all"]);
    for file in [".env", "plain.txt"] {
        let path = fixture.path("project").join(file);
        let text = std::fs::read_to_string(&path).expect("file");
        std::fs::write(&path, format!("{text}one more line\n")).expect("file");
    }
    let user = fixture.path("config.toml");
    let before = std::fs::read_to_string(&user).expect("config");
    std::fs::write(&user, format!("{before}\n{KEPT}")).expect("config");
    let calls = [
        ("read_file", json!({"path": ".env"})),
        ("shell", json!({"command": "cat .env"})),
        ("shell", json!({"command": "cat < ./.env"})),
        ("shell", json!({"command": "cat --from=.env"})),
        ("shell", json!({"command": "git show HEAD:.env"})),
        ("shell", json!({"command": "cat \"$PWD/.env\""})),
        ("shell", json!({"command": "cat {.env,}"})),
        ("shell", json!({"command": "cat ${NONE:-.env}"})),
        ("grep_files", json!({"pattern": "needle"})),
        ("glob_files", json!({"pattern": "**/*"})),
        ("shell", json!({"command": "cat .env.example"})),
        ("git_diff", json!({})),
        // It says something about the file and does not read it.
        (
            "shell",
            json!({"command": "git commit --allow-empty -qm .env"}),
        ),
    ];
    let mut turns: Vec<Turn> = calls
        .iter()
        .enumerate()
        .map(|(at, (tool, arguments))| Turn::call(&format!("c{at}"), tool, &arguments.to_string()))
        .collect();
    turns.push(Turn::text("done"));
    let provider = ScriptedProvider::start(turns);
    let shown = fixture.run(&provider, &["ask", "Go."], "");
    let results = results(&provider);
    assert_eq!(results.len(), calls.len(), "{shown}");
    for result in &results {
        assert!(!result.contains("needle-kept"), "{result}");
    }
    let (refused, results) = results.split_at(8);
    for refused in refused {
        assert!(refused.contains("refused by policy"), "{refused}");
    }
    let search = &results[0];
    for part in [
        "needle-plain",
        "needle-shown",
        // `secret.txt` is denied to `read_file` alone, and would be read here.
        "[files that a rule denies passed over: 2]",
    ] {
        assert!(search.contains(part), "{search}");
    }
    assert!(results[1].contains(".env.example"), "{}", results[1]);
    assert!(!results[1].contains(".env\\n"), "{}", results[1]);
    assert!(results[2].contains("needle-shown"), "{}", results[2]);
    assert!(!results[4].contains("refused by policy"), "{}", results[4]);
    assert!(results[3].contains("plain.txt"), "{}", results[3]);
    assert!(!results[3].contains("a/.env"), "{}", results[3]);
    assert!(
        results[3].contains("1 private file was left out"),
        "{}",
        results[3]
    );
}

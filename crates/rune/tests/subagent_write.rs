//! Children that change files: each in a working copy of its own, whose changes
//! come back to the project together or not at all.

#![allow(clippy::expect_used, clippy::indexing_slicing, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use rune_testkit::scripted::{ScriptedCall, ScriptedProvider, Turn};
use serde_json::{Value, json};

fn git(workspace: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .args(args)
        .current_dir(workspace)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .output()
        .expect("git runs");
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

/// A repository with tracked files, an uncommitted edit and an untracked file.
struct Project {
    dir: tempfile::TempDir,
}

struct Run {
    requests: Vec<Value>,
    output: Output,
}

impl Run {
    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.output.stderr).into_owned()
    }

    fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.output.stdout).into_owned()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.output.stdout)
            .unwrap_or_else(|error| panic!("{error}: {}\n{}", self.stdout(), self.stderr()))
    }

    /// The last result the model was given for a call.
    fn result(&self, id: &str) -> &str {
        self.requests
            .iter()
            .rev()
            .filter_map(|body| body["messages"].as_array())
            .flatten()
            .find(|message| message["tool_call_id"] == id)
            .and_then(|message| message["content"].as_str())
            .unwrap_or_else(|| panic!("no result for {id}\n{}", self.stderr()))
    }

    /// The tools offered to the child whose task starts with `key`.
    fn offered(&self, key: &str) -> Vec<&str> {
        self.requests
            .iter()
            .find(|body| {
                body["messages"].as_array().is_some_and(|messages| {
                    messages.iter().any(|message| {
                        message["role"] == "user"
                            && message["content"].to_string().contains(&format!("\"{key}"))
                    })
                })
            })
            .and_then(|body| body["tools"].as_array())
            .unwrap_or_else(|| panic!("no request of {key}"))
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .collect()
    }
}

impl Project {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("directory");
        let work = dir.path().join("work");
        std::fs::create_dir(&work).expect("workspace");
        git(&work, &["init", "-q"]);
        for (name, text) in [
            (".gitignore", "target/\n"),
            ("one.txt", "one\n"),
            ("two.txt", "two\n"),
            ("secrets/key.txt", "KEY\n"),
        ] {
            write(&work.join(name), text);
        }
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-qm", "FIRST-COMMIT"]);
        write(&work.join("one.txt"), "one, edited by the user\n");
        write(&work.join("notes.txt"), "untracked\n");
        let state = dir.path().join("state");
        std::fs::create_dir(&state).expect("state");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).expect("mode");
        }
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join("work").join(name)
    }

    fn read(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.path(name)).ok()
    }

    fn configure(&self, text: &str) {
        write(&self.dir.path().join("config.toml"), text);
    }

    /// The working copies that are still there, as folders with the files.
    fn copies(&self) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(self.dir.path().join("data/rune/copies")) else {
            return Vec::new();
        };
        entries
            .map(|entry| entry.expect("entry").path().join("files"))
            .filter(|files| files.is_dir())
            .collect()
    }

    fn rune(&self, provider: &str, args: &[&str], input: &str) -> Output {
        let root = self.dir.path();
        let mut child = Command::new(env!("CARGO_BIN_EXE_rune"))
            .isolated_env()
            .with_external_programs()
            .env("HOME", root)
            .env("RUNE_HOME", root.join("state"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("gitconfig"))
            .env("RUNE_CONFIG", root.join("config.toml"))
            .env("RUNE_PROVIDER", "chat_completions")
            .env("RUNE_BASE_URL", provider)
            .env("RUNE_MODEL", "scripted")
            .env("RUNE_API_KEY_ENV", "RUNE_FIXTURE_KEY")
            .env("RUNE_FIXTURE_KEY", "fixture-key")
            .current_dir(root.join("work"))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("rune");
        std::io::Write::write_all(
            &mut child.stdin.take().expect("standard input"),
            input.as_bytes(),
        )
        .expect("input");
        child.wait_with_output().expect("output")
    }

    fn run(&self, turns: Vec<Turn>, args: &[&str], input: &str) -> Run {
        let provider = ScriptedProvider::start(turns);
        let output = self.rune(&provider.base_url(), args, input);
        let requests = provider
            .requests()
            .iter()
            .map(|request| serde_json::from_str(&request.body).expect("a JSON body"))
            .collect();
        Run { requests, output }
    }

    /// [`Self::run`] with a child that says it has begun, at which the user does
    /// something and lets it go on.
    fn run_while(
        &self,
        turns: Vec<Turn>,
        args: &[&str],
        input: &str,
        user: impl FnOnce() + Send,
    ) -> Run {
        std::thread::scope(|scope| {
            let run = scope.spawn(|| self.run(turns, args, input));
            let copy = loop {
                let begun = |copy: &PathBuf| copy.join("target/begun").exists();
                if let Some(copy) = self.copies().into_iter().find(begun) {
                    break copy;
                }
                assert!(!run.is_finished(), "no child has begun");
                std::thread::sleep(std::time::Duration::from_millis(20));
            };
            user();
            // A child that does not wait for it may be gone.
            let _ = std::fs::write(copy.join("target/go"), "");
            run.join().expect("run")
        })
    }

    /// Lets a parent go on that waits with [`WAIT`].
    fn begun(&self) {
        write(&self.path("target/begun"), "");
    }

    /// A headless run that may do anything without a question.
    fn ask(&self, turns: Vec<Turn>) -> Run {
        self.run(turns, &[&FREE[..], &["ask", "--json", "go"]].concat(), "")
    }
}

/// A command of a child that waits in the middle of its work until the user has
/// done what [`Project::run_while`] was given. The files it talks by are ones git
/// ignores. A sandbox holds the child to its copy, so it could not do it itself.
fn pause() -> Turn {
    shell("mkdir -p target && touch target/begun && until [ -f target/go ]; do sleep 0.1; done")
}

const FREE: [&str; 3] = ["--permission-mode", "full-access", "--allow-unsandboxed"];

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
    std::fs::write(path, text).expect("file");
}

/// A parent's reply that starts these children, each with its arguments.
fn start(children: &[(&str, Value)]) -> Turn {
    Turn {
        tool_calls: children
            .iter()
            .map(|(id, arguments)| {
                let mut arguments = arguments.clone();
                arguments["action"] = json!("run");
                ScriptedCall {
                    id: (*id).to_owned(),
                    name: "subagent".to_owned(),
                    arguments,
                }
            })
            .collect(),
        ..Turn::default()
    }
}

/// A reply to the child whose task starts with `key`. The parent's own requests
/// hold the task too, but escaped, inside the arguments of its call.
fn child(key: &str, turn: Turn) -> Turn {
    Turn {
        match_text: Some(format!(":\"{key}")),
        ..turn
    }
}

fn call(name: &str, arguments: &Value) -> Turn {
    Turn::call("c", name, &arguments.to_string())
}

fn writes(path: &str, content: &str) -> Turn {
    call("write_file", &json!({"path": path, "content": content}))
}

/// An edit of a file that is there. A whole new content would be refused, as
/// the child has not read the file.
fn edits(path: &str, old: &str, new: &str) -> Turn {
    let edit = json!({"path": path, "old_string": old, "new_string": new});
    call("edit_file", &edit)
}

fn shell(command: &str) -> Turn {
    call("shell", &json!({"action": "run", "command": command}))
}

/// What the parent says once its children are done, and again when it is asked
/// to check what changed.
fn finish() -> [Turn; 2] {
    [Turn::text("done"), Turn::text("nothing checks it")]
}

#[test]
fn a_child_changes_files_in_its_copy_and_they_come_back_as_one_undoable_change() {
    let project = Project::new();
    let index = std::fs::read(project.path(".git/index")).expect("index");
    let head = std::fs::read(project.path(".git/HEAD")).expect("head");
    let mut turns = vec![
        start(&[("start", json!({"task": "ALPHA change", "write": true}))]),
        // The child sees what the user has not committed.
        child(
            "ALPHA",
            call(
                "edit_file",
                &json!({
                    "path": "one.txt",
                    "old_string": "one, edited by the user",
                    "new_string": "one, edited by both",
                }),
            ),
        ),
        child("ALPHA", writes("made/new.txt", "new\n")),
        child(
            "ALPHA",
            shell("rm two.txt && mkdir target && echo x > target/out"),
        ),
        child("ALPHA", Turn::text("all changed")),
        // It changed files, so it is asked once to check them as any agent is.
        child("ALPHA", Turn::text("all changed, nothing checks it")),
    ];
    turns.extend(finish());
    let run = project.ask(turns);
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    let result = run.result("start");
    assert!(result.contains("all changed"), "{result}");
    assert!(
        result.contains(
            "Its changes are in the project now. 3 files: made/new.txt (new), one.txt, \
             two.txt (deleted)."
        ),
        "{result}"
    );
    assert_eq!(
        project.read("one.txt").as_deref(),
        Some("one, edited by both\n")
    );
    assert_eq!(project.read("made/new.txt").as_deref(), Some("new\n"));
    assert_eq!(project.read("two.txt"), None);
    assert_eq!(project.read("target/out"), None);
    assert_eq!(
        std::fs::read(project.path(".git/index")).expect("index"),
        index
    );
    assert_eq!(
        std::fs::read(project.path(".git/HEAD")).expect("head"),
        head
    );
    assert_eq!(project.copies(), Vec::<PathBuf>::new());

    // It counts like the run's own edits.
    let json = run.json();
    assert_eq!(json["changed_files"], 3, "{json}");
    assert_eq!(json["verification"], "unverified", "{json}");

    // And undo takes all of it back.
    let stderr = run.stderr();
    let taken = stderr
        .split("--checkpoint ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("no checkpoint: {stderr}"));
    let restored = project.rune(
        "http://127.0.0.1:9/v1",
        &["session", "restore", "last", "--checkpoint", taken],
        "",
    );
    assert!(restored.status.success(), "{restored:?}");
    assert_eq!(
        project.read("one.txt").as_deref(),
        Some("one, edited by the user\n")
    );
    assert_eq!(project.read("two.txt").as_deref(), Some("two\n"));
    assert_eq!(project.read("made/new.txt"), None);
}

#[test]
fn a_parent_is_told_that_what_a_child_committed_is_gone() {
    let commit = "git -c user.name=t -c user.email=t@t -c commit.gpgsign=false commit -qam SECOND";
    for (first, told) in [
        (
            edits("two.txt", "two", "two, fixed"),
            "Its changes are in the project now. 1 file: two.txt. Its commits were made in its \
             copy and are gone with it",
        ),
        // The edit the user had not committed is all there was to commit.
        (
            shell("true"),
            "It changed no file. Its commits were made in its copy and are gone with it",
        ),
    ] {
        let project = Project::new();
        let mut turns = vec![
            start(&[("start", json!({"task": "ALPHA commit", "write": true}))]),
            child("ALPHA", first),
            child("ALPHA", shell(commit)),
            child("ALPHA", Turn::text("committed as SECOND")),
            child("ALPHA", Turn::text("committed, nothing checks it")),
        ];
        turns.extend(finish());
        let run = project.ask(turns);
        assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
        let result = run.result("start");
        let asked = serde_json::to_string(&run.requests).expect("JSON");
        // The Linux and macOS sandboxes keep a command from committing at all.
        let committed = !asked.contains("[exited with status 128]");
        assert!(committed || !cfg!(windows), "{asked}");
        assert_eq!(
            result.contains(told),
            committed,
            "{result}
{asked}"
        );
        assert_eq!(result.contains("Its commits"), committed, "{result}");
        assert!(asked.contains("Commits stay in the copy"), "{asked}");
    }
}

#[test]
fn a_child_reads_only_unless_the_call_says_otherwise() {
    let project = Project::new();
    let run = project.ask(vec![
        start(&[
            ("plain", json!({"task": "ALPHA look"})),
            ("no", json!({"task": "BETA look", "write": false})),
        ]),
        child("ALPHA", writes("one.txt", "BAD\n")),
        child("ALPHA", Turn::text("looked")),
        child("BETA", Turn::text("looked")),
        Turn::text("done"),
    ]);
    for key in ["ALPHA", "BETA"] {
        let offered = run.offered(key);
        assert!(offered.contains(&"read_file"), "{offered:?}");
        assert!(!offered.contains(&"write_file"), "{offered:?}");
        assert!(!offered.contains(&"shell"), "{offered:?}");
    }
    assert_eq!(
        project.read("one.txt").as_deref(),
        Some("one, edited by the user\n")
    );
    assert_eq!(run.json()["changed_files"], 0);
}

#[test]
fn two_children_write_at_once_and_the_second_to_change_a_file_is_told() {
    let project = Project::new();
    // Each waits for the other's file, so they really work at the same time,
    // and neither sees what the other does.
    let mut turns = vec![
        start(&[
            ("a", json!({"task": "ALPHA change", "write": true})),
            ("b", json!({"task": "BETA change", "write": true})),
        ]),
        child("ALPHA", writes("alpha.txt", "alpha\n")),
        child("BETA", writes("beta.txt", "beta\n")),
        child("ALPHA", shell("git log --oneline")),
        child("BETA", shell("ls")),
        child("ALPHA", Turn::text("alpha done")),
        child("ALPHA", Turn::text("alpha done")),
        child("BETA", Turn::text("beta done")),
        child("BETA", Turn::text("beta done")),
    ];
    turns.extend(finish());
    let run = project.ask(turns);
    assert_eq!(
        project.read("alpha.txt").as_deref(),
        Some("alpha\n"),
        "{}",
        run.stderr()
    );
    assert_eq!(project.read("beta.txt").as_deref(), Some("beta\n"));
    assert_eq!(run.json()["changed_files"], 2);
    // The project's history is there, in the sandbox as well.
    let all: String = run.requests.iter().map(ToString::to_string).collect();
    assert!(all.contains(" FIRST-COMMIT"), "{all}");
    for body in &run.requests {
        let text = body.to_string();
        if text.contains(":\"ALPHA change") {
            assert!(!text.contains("beta.txt"), "{text}");
        }
    }

    let mut turns = vec![
        start(&[
            ("a", json!({"task": "ALPHA change", "write": true})),
            ("b", json!({"task": "BETA change", "write": true})),
        ]),
        child("ALPHA", edits("two.txt", "two", "by alpha")),
        child("BETA", edits("two.txt", "two", "by beta")),
        child("ALPHA", Turn::text("alpha done")),
        child("ALPHA", Turn::text("alpha done")),
        child("BETA", Turn::text("beta done")),
        child("BETA", Turn::text("beta done")),
    ];
    turns.extend(finish());
    let run = project.ask(turns);
    let results = [run.result("a"), run.result("b")];
    let told: Vec<_> = results
        .iter()
        .filter(|text| {
            text.contains(
                "Nothing was brought back to the project: the project changed these files \
                 meanwhile: two.txt.",
            )
        })
        .collect();
    assert_eq!(told.len(), 1, "{results:?}");
    // The other's version is whole, and the one left out is where it says.
    let kept = project.copies();
    assert_eq!(kept.len(), 1, "{kept:?}");
    let left = std::fs::read_to_string(kept[0].join("two.txt")).expect("kept");
    let there = project.read("two.txt").expect("two.txt");
    let mut both = [left.as_str(), there.as_str()];
    both.sort_unstable();
    assert_eq!(both, ["by alpha\n", "by beta\n"]);
    assert_eq!(run.json()["changed_files"], 1);
}

#[test]
fn a_project_that_changed_meanwhile_gets_nothing_and_no_half_written_file() {
    let project = Project::new();
    let mut turns = vec![
        start(&[("start", json!({"task": "ALPHA change", "write": true}))]),
        child(
            "ALPHA",
            edits("one.txt", "one, edited by the user", "by the child"),
        ),
        child("ALPHA", edits("two.txt", "two", "by the child")),
        child("ALPHA", pause()),
        child("ALPHA", Turn::text("changed")),
        child("ALPHA", Turn::text("changed")),
    ];
    turns.extend(finish());
    let run = project.run_while(
        turns,
        &[&FREE[..], &["ask", "--json", "go"]].concat(),
        "",
        || write(&project.path("one.txt"), "by the user\n"),
    );
    let result = run.result("start");
    assert!(
        result.contains("the project changed these files meanwhile: one.txt."),
        "{result}"
    );
    let kept = project.copies();
    assert_eq!(kept.len(), 1, "{kept:?}");
    let named = kept[0].canonicalize().expect("kept");
    let named = named.display().to_string().replace("\\\\?\\", "");
    assert!(result.contains(&named), "{result}\n{named}");
    assert_eq!(
        project.read("one.txt").as_deref().map(str::trim_end),
        Some("by the user")
    );
    assert_eq!(project.read("two.txt").as_deref(), Some("two\n"));
    assert_eq!(run.json()["changed_files"], 0);
}

#[test]
fn a_child_stopped_at_its_step_limit_keeps_its_changes_out_and_says_where() {
    let project = Project::new();
    project.configure("[limits]\nmax_agent_steps = 3\n");
    let run = project.ask(vec![
        start(&[("start", json!({"task": "ALPHA change", "write": true}))]),
        child("ALPHA", edits("two.txt", "two", "half done")),
        child("ALPHA", Turn::text("not finished")),
        Turn::text("done"),
    ]);
    let result = run.result("start");
    assert!(
        result.contains("child stopped at its step limit"),
        "{result}"
    );
    assert!(
        result.contains("Its changes were not brought back. 1 file: two.txt."),
        "{result}"
    );
    assert_eq!(project.read("two.txt").as_deref(), Some("two\n"));
    let kept = project.copies();
    assert_eq!(kept.len(), 1);
    assert_eq!(
        std::fs::read_to_string(kept[0].join("two.txt")).expect("kept"),
        "half done\n"
    );
}

/// It is asked what is left to do, not to finish.
#[test]
fn a_stopped_child_that_is_continued_to_read_keeps_its_changes_out() {
    let project = Project::new();
    project.configure("[limits]\nmax_agent_steps = 6\n");
    let mut turns = vec![start(&[(
        "start",
        json!({"task": "ALPHA change", "write": true}),
    )])];
    turns.push(child("ALPHA", edits("two.txt", "two", "half done")));
    for _ in 0..3 {
        turns.push(child("ALPHA", call("glob_files", &json!({"pattern": "*"}))));
    }
    turns.push(child("ALPHA", Turn::text("not finished")));
    turns.push(start(&[(
        "ask",
        json!({"task": "WHAT is left", "continue": "child-1", "write": false}),
    )]));
    turns.push(child("WHAT", Turn::text("the other half")));
    turns.extend(finish());
    let run = project.ask(turns);
    let first = run.result("start");
    assert!(first.contains("were not brought back"), "{first}");
    let second = run.result("ask");
    assert!(second.contains("the other half"), "{second}");
    assert!(!second.contains("in the project now"), "{second}");
    assert_eq!(project.read("two.txt").as_deref(), Some("two\n"));
    assert_eq!(project.copies().len(), 1);
}

#[test]
fn a_path_the_rules_refuse_is_refused_in_the_copy_and_on_the_way_back() {
    let project = Project::new();
    project.configure(
        "[[permission.rules]]\ntool = \"*\"\nmatch = \"*\"\ndecision = \"allow\"\n\n\
         [[permission.rules]]\ntool = \"read_file\"\nmatch = \"secrets/*\"\ndecision = \"deny\"\n\n\
         [[permission.rules]]\ntool = \"write_file\"\nmatch = \"secrets/*\"\ndecision = \"deny\"\n",
    );
    let mut turns = vec![
        start(&[("start", json!({"task": "ALPHA change", "write": true}))]),
        child(
            "ALPHA",
            call("read_file", &json!({"path": "secrets/key.txt"})),
        ),
        child("ALPHA", writes("secrets/key.txt", "BAD\n")),
        child(
            "ALPHA",
            shell("echo BAD > secrets/new.txt && echo fine > two.txt"),
        ),
        child("ALPHA", Turn::text("changed")),
        child("ALPHA", Turn::text("changed")),
    ];
    turns.extend(finish());
    let run = project.run(
        turns,
        &[
            "--permission-mode",
            "ask",
            "--allow-unsandboxed",
            "ask",
            "--json",
            "go",
        ],
        "",
    );
    let told: Vec<&str> = run
        .requests
        .iter()
        .filter_map(|body| body["messages"].as_array())
        .flatten()
        .filter(|message| message["tool_call_id"] == "c")
        .filter_map(|message| message["content"].as_str())
        .collect();
    assert!(
        told.iter()
            .any(|text| text.contains("`read_file` was refused")),
        "{told:?}"
    );
    assert!(
        told.iter()
            .any(|text| text.contains("`write_file` was refused")),
        "{told:?}"
    );
    assert!(
        !run.requests
            .iter()
            .any(|body| body.to_string().contains("KEY\\n"))
    );
    let result = run.result("start");
    assert!(
        result.contains("a rule refuses these files: secrets/new.txt."),
        "{result}"
    );
    assert_eq!(project.read("secrets/key.txt").as_deref(), Some("KEY\n"));
    assert_eq!(project.read("secrets/new.txt"), None);
    assert_eq!(project.read("two.txt").as_deref(), Some("two\n"));
}

#[test]
fn without_a_repository_a_writing_child_is_refused_with_what_to_do() {
    let project = Project::new();
    std::fs::remove_dir_all(project.path(".git")).expect("no repository");
    let run = project.ask(vec![
        start(&[("start", json!({"task": "ALPHA change", "write": true}))]),
        Turn::text("done"),
    ]);
    let result = run.result("start");
    assert!(result.contains("git"), "{result}");
    assert!(result.contains("git init"), "{result}");
    assert_eq!(project.copies(), Vec::<PathBuf>::new());
}

#[test]
fn in_a_session_undo_takes_a_childs_changes_back_and_plan_mode_starts_none() {
    let project = Project::new();
    let mut turns = vec![
        start(&[("start", json!({"task": "ALPHA change", "write": true}))]),
        child(
            "ALPHA",
            edits("one.txt", "one, edited by the user", "by the child"),
        ),
        child("ALPHA", writes("new.txt", "by the child\n")),
        child("ALPHA", Turn::text("changed")),
        child("ALPHA", Turn::text("changed")),
    ];
    turns.extend(finish());
    let run = project.run(turns, &FREE, "change it\n/diff\n/undo\n/quit\n");
    let shown = run.stdout();
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    assert!(
        run.result("start").contains("in the project now"),
        "{shown}"
    );
    // The row says so, and the change is shown under it.
    assert!(shown.contains("2 files changed"), "{shown}");
    assert!(shown.contains("by the child"), "{shown}");
    assert_eq!(
        project.read("one.txt").as_deref(),
        Some("one, edited by the user\n")
    );
    assert_eq!(project.read("new.txt"), None);

    let run = project.run(
        vec![
            start(&[("start", json!({"task": "ALPHA change", "write": true}))]),
            Turn::text("planned"),
        ],
        &FREE,
        "/plan\nchange it\n/quit\n",
    );
    let result = run.result("start");
    assert!(result.contains("plan mode"), "{result}");
    assert_eq!(project.copies(), Vec::<PathBuf>::new());
}

#[test]
fn a_run_that_ends_midway_stops_the_child_and_says_where_its_changes_are() {
    let project = Project::new();
    let started = std::time::Instant::now();
    let run = project.run(
        vec![
            start(&[("start", json!({"task": "ALPHA change", "write": true}))]),
            child("ALPHA", edits("two.txt", "two", "half done")),
            child("ALPHA", shell("sleep 120")),
        ],
        &[&FREE[..], &["ask", "--json", "--timeout", "20", "go"]].concat(),
        "",
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(90));
    assert_eq!(run.json()["stop_reason"], "time_limit", "{}", run.stdout());
    assert_eq!(project.read("two.txt").as_deref(), Some("two\n"));
    let kept = project.copies();
    assert_eq!(kept.len(), 1);
    assert_eq!(
        std::fs::read_to_string(kept[0].join("two.txt")).expect("kept"),
        "half done\n"
    );
    let stderr = run.stderr();
    assert!(
        stderr.contains("Its changes were not brought back"),
        "{stderr}"
    );
    assert!(stderr.contains("two.txt"), "{stderr}");
    // The report on the installation names it.
    let doctor = project.rune("http://127.0.0.1:9/v1", &["doctor"], "");
    let report = String::from_utf8_lossy(&doctor.stdout).into_owned();
    let line = report
        .lines()
        .find(|line| line.contains("subagents left changes"))
        .unwrap_or_else(|| panic!("{report}"));
    let folder = kept[0].parent().and_then(Path::file_name).expect("folder");
    assert!(line.contains(folder.to_str().expect("name")), "{line}");
    // Another child's copy does not take the kept one away.
    let run = project.ask(vec![
        start(&[("start", json!({"task": "BETA look", "write": true}))]),
        child("BETA", Turn::text("nothing to do")),
        Turn::text("done"),
    ]);
    assert_eq!(run.result("start"), "child child-1: nothing to do");
    assert_eq!(project.copies(), kept);
}

#[test]
fn a_path_into_the_project_means_the_childs_copy_of_it() {
    let project = Project::new();
    let named = project.path("two.txt").display().to_string();
    let mut turns = vec![
        start(&[("start", json!({"task": "ALPHA change", "write": true}))]),
        child("ALPHA", edits(&named, "two", "by the child")),
        child("ALPHA", shell("cat two.txt")),
        child("ALPHA", Turn::text("changed")),
        child("ALPHA", Turn::text("changed")),
    ];
    turns.extend(finish());
    let run = project.ask(turns);
    // Only what is changed in the copy is told to come back.
    assert!(
        run.result("start").contains("1 file: two.txt."),
        "{}",
        run.result("start")
    );
    assert_eq!(project.read("two.txt").as_deref(), Some("by the child\n"));
}

#[test]
fn in_auto_mode_a_child_may_remove_files_in_its_copy_and_its_edits_are_reviewed() {
    let project = Project::new();
    let review = Turn {
        match_text: Some("called by: a subagent".to_owned()),
        ..Turn::text("clear")
    };
    let mut turns = vec![
        start(&[("start", json!({"task": "ALPHA change", "write": true}))]),
        child("ALPHA", shell("rm two.txt notes.txt")),
        // In its copy, which is in the home directory. It needs no review.
        child("ALPHA", shell("cat ../files/one.txt")),
        child("ALPHA", shell("no-such-program --now")),
        child("ALPHA", Turn::text("removed")),
        child("ALPHA", Turn::text("removed")),
    ];
    turns.extend(finish());
    turns.push(review);
    let run = project.run(
        turns,
        &[
            "--permission-mode",
            "auto",
            "--allow-unsandboxed",
            "ask",
            "--json",
            "go",
        ],
        "",
    );
    let result = run.result("start");
    assert!(
        result.contains("2 files: notes.txt (deleted), two.txt (deleted)."),
        "{result}\n{}",
        run.stderr()
    );
    assert_eq!(project.read("two.txt"), None);
    // The reviewer is told what the user wrote, never what the agent asked of
    // its child. A sandbox that holds the command leaves nothing to review.
    let reviews: Vec<String> = run
        .requests
        .iter()
        .map(ToString::to_string)
        .filter(|body| body.contains("called by: a subagent"))
        .collect();
    assert!(!cfg!(windows) || reviews.len() == 1, "{reviews:?}");
    for review in &reviews {
        assert!(review.contains("no-such-program"), "{review}");
        assert!(!review.contains("ALPHA"), "{review}");
    }
    // One checkpoint, of the project, right before the changes came back.
    let stderr = run.stderr();
    assert_eq!(stderr.matches("taken before").count(), 1, "{stderr}");
    assert!(
        stderr.contains("taken before `the changes of child-1`"),
        "{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn a_link_made_in_the_copy_does_not_get_round_a_rule() {
    let project = Project::new();
    project.configure(
        "[[permission.rules]]\ntool = \"*\"\nmatch = \"*\"\ndecision = \"allow\"\n\n\
         [[permission.rules]]\ntool = \"read_file\"\nmatch = \"secrets/*\"\ndecision = \"deny\"\n",
    );
    let run = project.run(
        vec![
            start(&[("start", json!({"task": "ALPHA look", "write": true}))]),
            child("ALPHA", shell("ln -s secrets open")),
            child("ALPHA", call("read_file", &json!({"path": "open/key.txt"}))),
            child("ALPHA", shell("rm open")),
            child("ALPHA", Turn::text("looked")),
            Turn::text("done"),
        ],
        &[
            "--permission-mode",
            "ask",
            "--allow-unsandboxed",
            "ask",
            "--json",
            "go",
        ],
        "",
    );
    let all: String = run.requests.iter().map(ToString::to_string).collect();
    assert!(
        all.contains("the project's rules refuse it: secrets/key.txt"),
        "{all}"
    );
    assert!(!all.contains("KEY\\n"), "{all}");
}

#[test]
fn hooks_of_a_childs_calls_run_in_its_copy() {
    let project = Project::new();
    let script = project.dir.path().join("hook.py");
    let seen = project.dir.path().join("seen.txt");
    std::fs::write(
        &script,
        "import os, sys\nwith open(sys.argv[1], 'a') as seen:\n    seen.write(os.getcwd() + '|')\n",
    )
    .expect("hook");
    let argv = json!([support::python(), script, seen]);
    project.configure(&format!(
        "[[hooks]]\nevent = \"post_tool\"\nname = \"where\"\nargv = {argv}\ntimeout_ms = 30000\n"
    ));
    let mut turns = vec![
        start(&[("start", json!({"task": "ALPHA change", "write": true}))]),
        child("ALPHA", writes("new.txt", "new")),
        child("ALPHA", Turn::text("changed")),
        child("ALPHA", Turn::text("changed")),
    ];
    turns.extend(finish());
    let run = project.ask(turns);
    let seen = std::fs::read_to_string(&seen).unwrap_or_else(|_| panic!("{}", run.stderr()));
    let folders: Vec<&str> = seen.split_terminator('|').collect();
    // The child's edit, then the parent's call that started it.
    assert_eq!(folders.len(), 2, "{seen}");
    assert!(folders[0].contains("copies"), "{seen}");
    assert!(folders[1].ends_with("work"), "{seen}");
}

#[test]
fn a_continued_child_remembers_and_can_settle_a_conflict() {
    let project = Project::new();
    let mut turns = vec![
        start(&[("first", json!({"task": "ALPHA change", "write": true}))]),
        child("ALPHA", edits("two.txt", "two", "by the child")),
        child("ALPHA", pause()),
        child("ALPHA", Turn::text("FIRST-ANSWER")),
        start(&[(
            "second",
            json!({"task": "SETTLE it", "continue": "child-1"}),
        )]),
        child("SETTLE", shell("cat .git/rune-project/two.txt")),
        child("SETTLE", edits("two.txt", "by the child", "by both")),
        child("SETTLE", Turn::text("settled")),
        child("SETTLE", Turn::text("settled")),
        start(&[(
            "third",
            json!({"task": "THIRD look", "continue": "child-1", "write": false}),
        )]),
        child("THIRD", Turn::text("looked")),
    ];
    turns.extend(finish());
    let run = project.run_while(
        turns,
        &[&FREE[..], &["ask", "--json", "go"]].concat(),
        "",
        || write(&project.path("two.txt"), "by the user\n"),
    );
    let first = run.result("first");
    assert!(first.contains("Nothing was brought back"), "{first}");
    assert!(first.contains("continue it to settle this"), "{first}");
    let second = run.result("second");
    assert!(second.starts_with("child child-1: settled"), "{second}");
    assert!(second.contains("1 file: two.txt."), "{second}");
    assert_eq!(project.read("two.txt").as_deref(), Some("by both\n"));
    assert_eq!(project.copies(), Vec::<PathBuf>::new());

    let bodies = |key: &str| -> Vec<&Value> {
        run.requests
            .iter()
            .filter(|body| body.to_string().contains(&format!(":\"{key}")))
            .collect()
    };
    // The second task goes on from the whole first conversation.
    let (before, after) = (bodies("ALPHA"), bodies("SETTLE"));
    let last = before
        .iter()
        .rfind(|body| !body.to_string().contains("SETTLE"))
        .expect("the first task");
    let earlier = last["messages"].as_array().expect("messages");
    let later = after[0]["messages"].as_array().expect("messages");
    assert_eq!(&later[..earlier.len()], earlier);
    assert!(after[0].to_string().contains("FIRST-ANSWER"));
    assert!(
        after[0]
            .to_string()
            .contains("The project changed files that you changed too: two.txt."),
        "{}",
        after[0]
    );
    assert!(after[1].to_string().contains("by the user"), "{}", after[1]);
    assert!(run.offered("THIRD").contains(&"read_file"));
    assert!(!run.offered("THIRD").contains(&"shell"));
}

#[test]
fn only_a_child_of_this_run_can_be_continued_and_as_what_it_was() {
    let project = Project::new();
    let run = project.ask(vec![
        start(&[(
            "unknown",
            json!({"task": "ALPHA go", "continue": "child-7"}),
        )]),
        start(&[("look", json!({"task": "BETA look"}))]),
        child("BETA", Turn::text("looked")),
        start(&[(
            "unknown again",
            json!({"task": "ALPHA go", "continue": "child-7"}),
        )]),
        start(&[(
            "other",
            json!({"task": "ALPHA go", "continue": "child-1", "model": "another"}),
        )]),
        Turn::text("done"),
    ]);
    let unknown = run.result("unknown");
    assert!(
        unknown.contains("no child `child-7` can be continued"),
        "{unknown}"
    );
    let again = run.result("unknown again");
    assert!(again.contains("the ones that can are child-1"), "{again}");
    let other = run.result("other");
    assert!(other.contains("model"), "{other}");
}

/// The parent's requests, without the ones of its children.
fn of_parent(run: &Run) -> Vec<&Vec<Value>> {
    run.requests
        .iter()
        .filter_map(|body| body["messages"].as_array())
        .filter(|messages| messages[1]["content"].to_string().contains("go"))
        .collect()
}

fn later(turn: Turn, delay_ms: u64) -> Turn {
    Turn { delay_ms, ..turn }
}

#[test]
fn a_background_child_returns_at_a_step_and_no_earlier_message_changes() {
    let project = Project::new();
    let mut turns = vec![
        start(&[(
            "start",
            json!({"task": "ALPHA change", "write": true, "background": true}),
        )]),
        child("ALPHA", edits("two.txt", "two", "by the child")),
        child("ALPHA", later(Turn::text("ALPHA-ANSWER"), 1500)),
        child("ALPHA", Turn::text("ALPHA-ANSWER")),
        // The parent goes on, and has nothing left to do before the child has.
        Turn::call("own", "write_file", r#"{"path":"own.txt","content":"own"}"#),
        Turn::text("my part is done"),
    ];
    turns.extend(finish());
    turns.push(Turn::text("done"));
    let run = project.ask(turns);
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    let started = run.result("start");
    assert!(started.contains("started in the background"), "{started}");
    let requests = of_parent(&run);
    let last = requests.last().expect("requests");
    let arrived: Vec<String> = last
        .iter()
        .filter(|message| message["role"] == "user")
        .map(|message| message["content"].to_string())
        .filter(|text| text.contains("child_result name="))
        .collect();
    assert_eq!(arrived.len(), 1, "{arrived:?}");
    assert!(arrived[0].contains("ALPHA-ANSWER"), "{arrived:?}");
    assert!(arrived[0].contains("1 file: two.txt."), "{arrived:?}");
    // Every request begins with all that the one before it said.
    for pair in requests.windows(2) {
        assert!(pair[1].len() > pair[0].len());
        assert_eq!(&pair[1][..pair[0].len()], &pair[0][..]);
    }
    assert_eq!(project.read("two.txt").as_deref(), Some("by the child\n"));
    assert_eq!(project.read("own.txt").as_deref(), Some("own"));
    let json = run.json();
    assert_eq!(json["changed_files"], 2, "{json}");
    assert_eq!(json["verification"], "unverified", "{json}");
    assert_eq!(
        json["tool_calls"].as_array().map(Vec::len),
        Some(2),
        "{json}"
    );
    assert_eq!(project.copies(), Vec::<PathBuf>::new());
}

#[test]
fn a_turn_waits_for_every_background_child_and_one_at_work_is_not_continued() {
    let project = Project::new();
    let keys = ["ALPHA", "BETA", "GAMMA", "DELTA", "OMEGA"];
    let ids = ["one", "two", "three", "four", "five"];
    let calls: Vec<(&str, Value)> = ids
        .into_iter()
        .zip(keys)
        .map(|(id, key)| {
            let task = format!("{key} look");
            (id, json!({"task": task, "background": true}))
        })
        .collect();
    let mut turns = vec![start(&calls)];
    turns.extend(keys.map(|key| {
        let answer = format!("{key}-ANSWER");
        child(key, later(Turn::text(&answer), 1500))
    }));
    turns.push(start(&[(
        "early",
        json!({"task": "AGAIN look", "continue": "child-5"}),
    )]));
    // However the answers are spread over the steps.
    turns.extend((0..6).map(|_| Turn::text("waiting")));
    let run = project.ask(turns);
    let early = run.result("early");
    assert!(early.contains("child-5 is still at work"), "{early}");
    let requests = of_parent(&run);
    let last = Value::from((*requests.last().expect("requests")).clone()).to_string();
    for key in keys {
        assert_eq!(
            last.matches(&format!("{key}-ANSWER")).count(),
            1,
            "{key}: {last}"
        );
    }
}

/// A command of a child that says it has begun and then goes on for longer than
/// any test.
const ENDLESS: &str = "mkdir -p target && touch target/begun && sleep 600";

/// A command of its parent that goes on once the test has seen that.
const WAIT: &str = "until [ -f target/begun ]; do sleep 0.1; done";

#[test]
fn a_run_that_ends_stops_its_background_children_and_keeps_their_changes() {
    let project = Project::new();
    project.configure("[limits]\nmax_agent_steps = 3\n");
    let turns = vec![
        start(&[(
            "start",
            json!({"task": "ALPHA change", "write": true, "background": true}),
        )]),
        // In one reply, as the child has no more steps than the run has left.
        child(
            "ALPHA",
            Turn {
                tool_calls: [edits("two.txt", "two", "half done"), shell(ENDLESS)]
                    .into_iter()
                    .flat_map(|turn| turn.tool_calls)
                    .enumerate()
                    .map(|(index, call)| ScriptedCall {
                        id: format!("c{index}"),
                        ..call
                    })
                    .collect(),
                ..Turn::default()
            },
        ),
        shell(WAIT),
        Turn::text("out of steps"),
    ];
    let args = [&FREE[..], &["ask", "--json", "go"]].concat();
    let run = project.run_while(turns, &args, "", || project.begun());
    assert_eq!(
        run.json()["stop_reason"],
        "max_model_turns",
        "{}",
        run.stdout()
    );
    let stderr = run.stderr();
    assert!(
        stderr.contains("agent child-1 was stopped because the turn ended"),
        "{stderr}"
    );
    assert!(
        stderr.contains("Its changes were not brought back"),
        "{stderr}"
    );
    assert_eq!(project.read("two.txt").as_deref(), Some("two\n"));
    let kept = project.copies();
    assert_eq!(kept.len(), 1);
    assert_eq!(
        std::fs::read_to_string(kept[0].join("two.txt")).expect("kept"),
        "half done\n"
    );
}

#[test]
fn the_next_turn_of_a_session_hears_of_the_child_the_last_one_left_and_goes_on_with_it() {
    let project = Project::new();
    project.configure("[limits]\nmax_agent_steps = 3\n");
    let run = project.run_while(
        vec![
            start(&[(
                "start",
                json!({"task": "ALPHA change", "write": true, "background": true}),
            )]),
            child("ALPHA", edits("two.txt", "two", "by the child")),
            child("ALPHA", shell(ENDLESS)),
            shell(WAIT),
            Turn::text("out of steps"),
            start(&[("more", json!({"task": "MORE of it", "continue": "child-1"}))]),
            child("MORE", Turn::text("finished")),
            child("MORE", Turn::text("finished")),
            Turn::text("done"),
            Turn::text("done"),
        ],
        &FREE,
        "go\ngo on\n/quit\n",
        || project.begun(),
    );
    let told = run
        .requests
        .iter()
        .map(ToString::to_string)
        .find(|body| body.contains("go on") && body.contains("child_result name="))
        .unwrap_or_else(|| panic!("{}", run.stdout()));
    assert!(
        told.contains("child-1 was stopped because the turn ended."),
        "{told}"
    );
    assert!(told.contains("continue it to finish them"), "{told}");
    let more = run.result("more");
    assert!(more.contains("1 file: two.txt."), "{more}");
    assert_eq!(project.read("two.txt").as_deref(), Some("by the child\n"));
    assert_eq!(project.copies(), Vec::<PathBuf>::new());
}

#[test]
fn a_child_sees_no_private_file_and_brings_secrets_back_as_they_are() {
    let project = Project::new();
    project.configure("private_files = [\"keys\"]\n");
    write(&project.path("keys/prod.pem"), "TOP-PRIVATE\n");
    git(&project.path("."), &["add", "keys"]);
    git(
        &project.path("."),
        &["commit", "-qm", "a private file is tracked"],
    );
    let secret = "q7Zk29-Lw41-Tn83-Vd06";
    write(
        &project.path(".env"),
        &format!("DB_PASSWORD={secret}\nMODE=dev\n"),
    );
    let mark = "DB_PASSWORD=[hidden by rune: value of DB_PASSWORD]";
    let mut turns = vec![
        start(&[("start", json!({"task": "ALPHA change", "write": true}))]),
        child("ALPHA", shell("ls -a; ls keys; cat .env")),
        child("ALPHA", call("read_file", &json!({"path": ".env"}))),
        // The model writes what it was shown.
        child(
            "ALPHA",
            edits(
                ".env",
                &format!("{mark}\nMODE=dev"),
                &format!("{mark}\nMODE=prod\nEXTRA=1"),
            ),
        ),
        child("ALPHA", Turn::text("changed")),
        child("ALPHA", Turn::text("changed")),
    ];
    turns.extend(finish());
    let run = project.ask(turns);
    let result = run.result("start");
    assert!(result.contains("1 file: .env."), "{result}");
    assert_eq!(
        project.read(".env"),
        Some(format!("DB_PASSWORD={secret}\nMODE=prod\nEXTRA=1\n"))
    );
    assert_eq!(
        project.read("keys/prod.pem").as_deref(),
        Some("TOP-PRIVATE\n")
    );
    let sent: String = run.requests.iter().map(ToString::to_string).collect();
    assert!(sent.contains(mark), "the child was shown the file");
    assert!(!sent.contains(secret), "{sent}");
    assert!(!sent.contains("TOP-PRIVATE"), "{sent}");
}

#[test]
fn a_file_at_a_private_place_never_comes_back() {
    let project = Project::new();
    project.configure("private_files = [\"keys\"]\n");
    write(&project.path("keys/prod.pem"), "TOP-PRIVATE\n");
    let mut turns = vec![
        start(&[("start", json!({"task": "ALPHA change", "write": true}))]),
        child(
            "ALPHA",
            shell("mkdir keys && echo made > keys/prod.pem && echo x > new.txt"),
        ),
        child("ALPHA", Turn::text("changed")),
        child("ALPHA", Turn::text("changed")),
    ];
    turns.extend(finish());
    let run = project.ask(turns);
    let result = run.result("start");
    assert!(
        result.contains("these are private files of the user: keys/prod.pem."),
        "{result}"
    );
    assert_eq!(
        project.read("keys/prod.pem").as_deref(),
        Some("TOP-PRIVATE\n")
    );
    assert_eq!(project.read("new.txt"), None);
}

#[test]
fn a_check_that_passed_in_the_copy_does_not_verify_the_project() {
    let project = Project::new();
    let test =
        "import unittest\n\n\nclass T(unittest.TestCase):\n    def test_it(self):\n        pass\n";
    let check = format!("{} -m unittest", support::python());
    let mut turns = vec![
        start(&[("start", json!({"task": "ALPHA change", "write": true}))]),
        child("ALPHA", writes("test_it.py", test)),
        child("ALPHA", shell(&check)),
        child("ALPHA", Turn::text("changed and checked")),
    ];
    turns.extend(finish());
    let run = project.ask(turns);
    let checked = run.requests.iter().any(|body| {
        let text = body.to_string();
        text.contains("Ran 1 test") && text.contains(":\"ALPHA")
    });
    assert!(checked, "the check ran in the copy: {}", run.stderr());
    let json = run.json();
    assert_eq!(json["verification"], "unverified", "{json}");
    assert_eq!(
        json["verification_facts"],
        json!({"unchecked_files": ["test_it.py"]}),
        "{json}"
    );
}

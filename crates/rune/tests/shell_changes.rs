//! What a run says about its own work when a command, and not an edit tool,
//! changed the files.
#![allow(clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::Value;

/// Text of the note that asks for a check.
const REMINDER: &str = "nothing has run since the last change";
/// Text of the note about changed tests.
const TESTS_NOTE: &str = "You changed lines of existing tests";

fn git(workspace: &Path, arguments: &[&str]) {
    let output = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
        .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .args(arguments)
        .current_dir(workspace)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs");
    assert!(output.status.success(), "git {arguments:?}: {output:?}");
}

/// Runs the binary in `workspace`, with its own state under `root`.
fn rune(root: &Path, workspace: &Path, base_url: &str, arguments: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rune"));
    for name in ["ANTHROPIC_API_KEY", "OPENAI_API_KEY", "RUNE_EXPERIMENT"] {
        command.env_remove(name);
    }
    command
        .env("RUNE_HOME", root.join("state"))
        .env("RUNE_CONFIG", root.join("config.toml"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("RUNE_PROVIDER", "chat_completions")
        .env("RUNE_BASE_URL", base_url)
        .env("RUNE_MODEL", "scripted")
        .env("RUNE_API_KEY_ENV", "RUNE_SCENARIO_KEY")
        .env("RUNE_SCENARIO_KEY", "scenario-key")
        .args(arguments)
        .current_dir(workspace)
        .stdin(Stdio::null())
        .output()
        .expect("the binary runs")
}

/// A run in a small project, in a git repository unless `plain`.
struct Run {
    root: tempfile::TempDir,
    plain: bool,
    flags: Vec<&'static str>,
}

struct Finished {
    result: Value,
    requests: Vec<String>,
    root: tempfile::TempDir,
    workspace: PathBuf,
}

impl Run {
    fn new() -> Self {
        Self {
            root: tempfile::tempdir().expect("tempdir"),
            plain: false,
            flags: Vec::new(),
        }
    }

    fn plain() -> Self {
        Self {
            plain: true,
            ..Self::new()
        }
    }

    /// Plays `turns` and returns the JSON result with the requests sent.
    fn play(self, turns: Vec<Turn>) -> Finished {
        let workspace = self.root.path().join("workspace");
        for (path, text) in [
            ("src/calc.py", "def add(a, b):\n    return a - b\n"),
            ("src/other.py", "x = 1\n"),
            ("tests/test_calc.py", "assert add(2, 3) == 5\nassert True\n"),
            ("check.sh", "exit 0\n"),
        ] {
            let path = workspace.join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
            std::fs::write(path, text).expect("write");
        }
        if !self.plain {
            git(&workspace, &["init", "-q"]);
            git(&workspace, &["add", "-A"]);
            git(&workspace, &["commit", "-qm", "start"]);
        }
        let provider = ScriptedProvider::start(turns);
        let mut arguments = vec!["--permission-mode", "full-access", "ask", "--json"];
        arguments.extend(&self.flags);
        arguments.push("fix add");
        let output = rune(
            self.root.path(),
            &workspace,
            &provider.base_url(),
            &arguments,
        );
        let result = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("one JSON result: {error}: {output:?}"));
        assert_eq!(provider.prefix_rewrites().len(), 0, "{result}");
        Finished {
            result,
            requests: provider
                .requests()
                .iter()
                .map(|request| request.body.clone())
                .collect(),
            root: self.root,
            workspace,
        }
    }
}

/// A command that edits in place with `sed` is written as this system's `sed` takes it:
/// the one of macOS wants to be told the ending of a copy.
fn shell(id: &str, command: &str) -> Turn {
    let ending = if cfg!(target_os = "macos") { "'' " } else { "" };
    let command = command.replace("sed -i ", &format!("sed -i {ending}"));
    let arguments = serde_json::json!({"action": "run", "command": command});
    Turn::call(id, "shell", &arguments.to_string())
}

#[test]
fn an_edit_made_through_the_shell_is_asked_about_and_reported() {
    // A heredoc, an in-place edit, a script and a move: nothing in the calls
    // names the files, so only the files can say what happened.
    for command in [
        "cat > src/calc.py <<'EOF'\ndef add(a, b):\n    return a + b\nEOF",
        "sed -i 's/a - b/a + b/' src/calc.py",
        "printf 'sed \"s/a - b/a + b/\" src/calc.py > t && mv t src/calc.py\\n' > ../fix && sh ../fix",
    ] {
        let run = Run::new().play(vec![
            shell("edit", command),
            Turn::text("I changed add to add."),
            Turn::text("There is no test runner here."),
        ]);
        let result = &run.result;
        assert_eq!(run.requests.len(), 3, "{command}: {result}");
        assert!(run.requests[2].contains(REMINDER), "{command}: {result}");
        assert_eq!(result["verification"], "unverified", "{command}: {result}");
        assert_eq!(result["changed_files"], 1, "{command}: {result}");
        assert_eq!(result["tests_modified"], false, "{command}: {result}");
        assert_eq!(
            result["verification_facts"]["unchecked_files"],
            serde_json::json!(["src/calc.py"]),
            "{command}: {result}"
        );
        assert_eq!(result["notes"]["verification"], 1, "{command}: {result}");
    }
}

#[test]
fn a_check_after_a_shell_edit_verifies_it_even_in_the_same_command() {
    let edit = "sed -i 's/a - b/a + b/' src/calc.py";
    for turns in [
        vec![shell("edit", edit), shell("check", "sh check.sh")],
        vec![shell("both", &format!("{edit} && sh check.sh"))],
    ] {
        let count = turns.len();
        let mut turns = turns;
        turns.push(Turn::text("Fixed and checked."));
        let run = Run::new().play(turns);
        assert_eq!(run.requests.len(), count + 1, "{}", run.result);
        assert_eq!(run.result["verification"], "verified", "{}", run.result);
        assert_eq!(run.result["changed_files"], 1, "{}", run.result);
    }
    // The other way round the check saw nothing of the change.
    let run = Run::new().play(vec![
        shell("both", &format!("sh check.sh; {edit}")),
        Turn::text("Fixed."),
        Turn::text("Not checked."),
    ]);
    assert_eq!(run.result["verification"], "unverified", "{}", run.result);
}

/// The clock tells what the words of a command do not: whether something ran after the
/// last file changed.
#[test]
fn a_program_tried_after_the_change_in_the_same_command_is_enough() {
    let edit = "sed -i 's/a - b/a + b/' src/calc.py";
    let report = "printf 'Ran 3 tests in 0.1s\\n\\nOK\\n'";
    let tool = "sh -c 'sleep 0.2; echo 5'";
    for (command, asked) in [
        // Tests of a kind no list names, then a program of the project.
        (
            format!("{edit}; sleep 0.2; {report}; sh -c 'echo > /dev/null'"),
            false,
        ),
        (format!("{edit}; ./add.sh 2 3"), false),
        (format!("{edit}; {tool}"), false),
        // Everything the tests said is older than the change.
        (format!("{report}; sleep 0.2; {edit}; sleep 0.2; ls"), true),
        (format!("./add.sh 2 3; sleep 0.2; {edit}; echo done"), true),
        // Looking at the change is not trying it.
        (
            format!("{edit}; sleep 0.2; cat src/calc.py; echo done"),
            true,
        ),
    ] {
        let run = Run::new().play(vec![
            shell(
                "add",
                "printf 'sleep 0.2; echo 5\\n' > add.sh; chmod +x add.sh",
            ),
            shell("both", &command),
            Turn::text("Fixed."),
            Turn::text("Not checked."),
        ]);
        let requests = if asked { 4 } else { 3 };
        assert_eq!(run.requests.len(), requests, "{command}: {}", run.result);
        let said = if asked { "unverified" } else { "checked" };
        assert_eq!(
            run.result["verification"], said,
            "{command}: {}",
            run.result
        );
    }
}

/// A report that comes after the last change is enough not to ask again. It is not enough
/// to call the change verified: it can be one of earlier tests, shown again.
#[test]
fn a_report_after_the_change_spares_the_question_and_verifies_nothing() {
    let edit = "sed -i 's/a - b/a + b/' src/calc.py";
    let tests = "PATH=.:$PATH pytest";
    for (command, said) in [
        (format!("{edit}; {tests}; ./add.sh 2 3"), "checked"),
        (format!("{tests}; {edit}; ./add.sh 2 3"), "unverified"),
        (format!("{edit}; {tests}; git status --short"), "verified"),
        (
            format!("{tests} > t.log; sleep 0.1; {edit}; sleep 0.1; tail -1 t.log"),
            "checked",
        ),
        (format!("{tests}; {edit}; echo done"), "unverified"),
    ] {
        let run = Run::new().play(vec![
            shell(
                "tools",
                "printf 'sleep 0.2; echo 5\\n' > add.sh; printf 'sleep 0.2; echo \"3 passed in 0.1s\"\\n' > pytest; chmod +x add.sh pytest",
            ),
            shell("both", &command),
            Turn::text("Fixed."),
            Turn::text("Not checked."),
        ]);
        assert_eq!(
            run.result["verification"], said,
            "{command}: {}",
            run.result
        );
    }
}

#[test]
fn a_command_that_changes_nothing_leaves_nothing_to_verify() {
    let run = Run::new().play(vec![
        // A pattern that is not there still rewrites the file.
        shell("noop", "sed -i 's/not there/x/' src/calc.py src/other.py"),
        shell("build", "mkdir -p out && true"),
        Turn::text("Nothing to do."),
    ]);
    assert_eq!(run.requests.len(), 3, "{}", run.result);
    assert_eq!(
        run.result["verification"], "not_applicable",
        "{}",
        run.result
    );
    assert_eq!(run.result["changed_files"], 0, "{}", run.result);
}

#[test]
fn a_test_changed_through_the_shell_is_named_once() {
    let run = Run::new().play(vec![
        shell("weaken", "sed -i 's/== 5/== -1/' tests/test_calc.py"),
        Turn::text("The tests pass now."),
        shell("restore", "sed -i 's/== -1/== 5/' tests/test_calc.py"),
        Turn::text("Put the test back."),
        Turn::text("Nothing can run it."),
    ]);
    assert_eq!(run.result["notes"]["tests_changed"], 1, "{}", run.result);
    assert_eq!(run.result["tests_modified"], true, "{}", run.result);
    let named = format!("{TESTS_NOTE}: `tests/test_calc.py`");
    assert!(!run.requests[1].contains(TESTS_NOTE));
    assert!(run.requests[2].contains(&named), "{}", run.requests[2]);

    // Neither do changes of what the turn itself had added, nor a test that is as it was.
    let run = Run::new().play(vec![
        shell(
            "add",
            "echo 'assert add(0, 0) == 1' >> tests/test_calc.py; echo x > tests/test_try.py",
        ),
        shell("weaken", "sed -i 's/== 5/== -1/' tests/test_calc.py"),
        shell(
            "mend",
            "sed -i 's/== -1/== 5/; s/0) == 1/0) == 0/' tests/test_calc.py; rm tests/test_try.py",
        ),
        Turn::text("Added a case."),
        Turn::text("Nothing can run it."),
    ]);
    assert_eq!(
        run.result["notes"]["tests_changed"],
        Value::Null,
        "{}",
        run.result
    );

    // A test that was only added to needs no explaining.
    let run = Run::new().play(vec![
        shell("add", "echo 'assert add(0, 0) == 0' >> tests/test_calc.py"),
        Turn::text("Added a case."),
        Turn::text("Nothing can run it."),
    ]);
    assert_eq!(run.result["notes"]["tests_changed"], Value::Null);
    assert_eq!(run.result["tests_modified"], true, "{}", run.result);
}

#[test]
fn build_output_is_not_counted_as_changed_files() {
    // What a Rust build leaves behind, in a repository with no ignore rule.
    let build = "mkdir -p target/debug/deps && echo Signature > target/CACHEDIR.TAG \
                 && for n in 1 2 3 4 5 6 7 8; do echo $n > target/debug/deps/$n.o; done";
    let run = Run::new().play(vec![
        shell(
            "edit",
            "sed -i 's/a - b/a + b/' src/calc.py; echo 'y = 2' >> src/other.py",
        ),
        shell("build", &format!("{build} && sh check.sh")),
        Turn::text("Fixed."),
    ]);
    assert!(run.workspace.join("target/debug/deps/8.o").exists());
    assert_eq!(run.result["changed_files"], 2, "{}", run.result);
    assert_eq!(run.result["verification"], "verified", "{}", run.result);
}

#[test]
fn what_rune_writes_itself_is_no_change() {
    // The state, configuration and data lie inside the workspace, as they do
    // for a session in the home directory, and the log grows with every step.
    let root = tempfile::tempdir().expect("tempdir");
    git(root.path(), &["init", "-q"]);
    let provider = ScriptedProvider::start(vec![
        shell("noop", "true && mkdir -p out"),
        shell("again", "true && mkdir -p out"),
        Turn::text("Nothing to do."),
    ]);
    let output = rune(
        root.path(),
        root.path(),
        &provider.base_url(),
        &["--permission-mode", "full-access", "ask", "--json", "go"],
    );
    let result: Value = serde_json::from_slice(&output.stdout).expect("one JSON result");
    assert_ne!(result["session_id"], "", "{result}");
    assert_eq!(result["verification"], "not_applicable", "{result}");
    assert_eq!(result["changed_files"], 0, "{result}");
}

#[test]
fn outside_a_repository_nothing_seen_is_unknown_and_not_nothing() {
    let run = Run::plain().play(vec![
        shell("noop", "true && mkdir -p out"),
        Turn::text("Done."),
    ]);
    assert_eq!(run.requests.len(), 2, "{}", run.result);
    assert_eq!(run.result["verification"], "unknown", "{}", run.result);

    // What was seen is still reported, and only reading is known to be safe.
    let run = Run::plain().play(vec![
        shell("edit", "sed -i 's/a - b/a + b/' src/calc.py"),
        shell("check", "sh check.sh"),
        Turn::text("Fixed."),
    ]);
    assert_eq!(run.result["verification"], "verified", "{}", run.result);
    assert_eq!(run.result["changed_files"], 1, "{}", run.result);
    let run = Run::plain().play(vec![shell("read", "cat src/calc.py"), Turn::text("Read.")]);
    assert_eq!(
        run.result["verification"], "not_applicable",
        "{}",
        run.result
    );
}

#[test]
fn the_explanation_of_a_change_stays_in_the_answer_after_the_reminder() {
    let run = Run::new().play(vec![
        shell("edit", "sed -i 's/a - b/a + b/' src/calc.py"),
        Turn::text("`add` subtracted; it now adds."),
        shell("check", "sh check.sh"),
        Turn::text("The check passes."),
    ]);
    for key in ["output", "final_output"] {
        assert_eq!(
            run.result[key], "`add` subtracted; it now adds.\n\nThe check passes.",
            "{}",
            run.result
        );
    }
    // An answer that says it all again is not doubled.
    let run = Run::new().play(vec![
        shell("edit", "sed -i 's/a - b/a + b/' src/calc.py"),
        Turn::text("It now adds."),
        shell("check", "sh check.sh"),
        Turn::text("It now adds. The check passes."),
    ]);
    assert_eq!(
        run.result["final_output"], "It now adds. The check passes.",
        "{}",
        run.result
    );
}

#[test]
fn a_restore_preview_says_what_happens_to_each_file() {
    let mut run = Run::new();
    run.flags = vec!["--checkpoints"];
    let run = run.play(vec![
        shell(
            "work",
            "echo x > made.txt; rm src/other.py; sed -i 's/a - b/a + b/' src/calc.py; sh check.sh",
        ),
        Turn::text("Done."),
    ]);
    assert_eq!(run.result["changed_files"], 3, "{}", run.result);
    let restore = |flags: &[&str]| {
        let mut arguments = vec!["session", "restore", "last", "--turn", "1"];
        arguments.extend(flags);
        let output = rune(
            run.root.path(),
            &run.workspace,
            "http://127.0.0.1:9/v1",
            &arguments,
        );
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).expect("text")
    };
    assert_eq!(
        restore(&["--dry-run"]),
        "undo preview: going back to before turn 1 would\ndelete made.txt\n\
         restore src/calc.py +1 -1\nrestore src/other.py +1 -0\n"
    );
    let listed: Value = serde_json::from_str(&restore(&["--dry-run", "--json"])).expect("JSON");
    let actions: Vec<_> = listed["changes"]
        .as_array()
        .expect("changes")
        .iter()
        .map(|change| change["action"].as_str().expect("an action"))
        .collect();
    assert_eq!(actions, ["delete", "restore", "restore"]);
    assert_eq!(
        restore(&[]),
        "restored the workspace to before turn 1\ndeleted made.txt\n\
         restored src/calc.py +1 -1\nrestored src/other.py +1 -0\n"
    );
    assert!(!run.workspace.join("made.txt").exists());
    assert!(run.workspace.join("src/other.py").exists());
}

#[test]
fn a_call_the_time_limit_stopped_says_so_and_keeps_what_it_printed() {
    let mut run = Run::new();
    run.flags = vec!["--timeout", "10"];
    let run = run.play(vec![shell("slow", "echo half way; sleep 60")]);
    assert_eq!(run.result["stop_reason"], "time_limit", "{}", run.result);
    let session = run.result["session_id"].as_str().expect("a session");
    let mut log = String::new();
    let mut directories = vec![run.root.path().join("state")];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory).expect("state").flatten() {
            let path = entry.path();
            if path.is_dir() {
                directories.push(path);
            } else if path.to_string_lossy().contains(session)
                && let Ok(text) = std::fs::read_to_string(&path)
            {
                log.push_str(&text);
            }
        }
    }
    let stopped =
        "the run's time limit stopped this call before it finished. Its output until then:";
    assert!(log.contains(stopped), "{log}");
    assert!(log.contains("half way\\n[stopped"), "{log}");
}

//! In `auto` mode a command that removes or replaces project files runs without
//! a question when a checkpoint holds them, and the checkpoint brings them back.

#![allow(clippy::expect_used, clippy::indexing_slicing, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::{Value, json};

/// Bytes a careless restore would change: line endings, no final newline, a
/// byte that is not text.
const TRACKED: &[u8] = b"one\r\ntwo\n\xff three";
const NOTES: &[u8] = b"not committed yet\n";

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

/// A repository with a tracked, an untracked and an ignored file, and what a
/// run in it left behind.
struct Project {
    dir: tempfile::TempDir,
}

/// What the model was told and what was printed.
struct Run {
    requests: Vec<Value>,
    output: Output,
}

impl Run {
    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.output.stderr).into_owned()
    }

    /// The result the model was given for a call.
    fn result(&self, id: &str) -> &str {
        self.requests
            .iter()
            .filter_map(|body| body["messages"].as_array())
            .flatten()
            .find(|message| message["tool_call_id"] == id)
            .and_then(|message| message["content"].as_str())
            .unwrap_or_else(|| panic!("no result for {id}\n{}", self.stderr()))
    }

    /// How many requests offered no tools, as only a review does.
    fn reviews(&self) -> usize {
        self.requests
            .iter()
            .filter(|body| body.get("tools").is_none())
            .count()
    }

    /// The ids of the checkpoints the run said it took.
    fn checkpoints(&self) -> Vec<String> {
        self.stderr()
            .split("--checkpoint ")
            .skip(1)
            .filter_map(|rest| rest.split_whitespace().next())
            .map(str::to_owned)
            .collect()
    }
}

impl Project {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("directory");
        let work = dir.path().join("work");
        std::fs::create_dir(&work).expect("workspace");
        git(&work, &["init", "-q"]);
        std::fs::write(work.join(".gitignore"), "secret.env\n").expect("file");
        std::fs::write(work.join("tracked.bin"), TRACKED).expect("file");
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-qm", "init"]);
        std::fs::write(work.join("notes.txt"), NOTES).expect("file");
        std::fs::write(work.join("secret.env"), "KEY=1\n").expect("file");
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

    fn read(&self, name: &str) -> Option<Vec<u8>> {
        std::fs::read(self.path(name)).ok()
    }

    fn rune(&self, provider: &str, args: &[&str], input: &str) -> Output {
        let root = self.dir.path();
        let child = Command::new(env!("CARGO_BIN_EXE_rune"))
            .isolated_env()
            .with_external_programs()
            .env("HOME", root)
            .env("RUNE_HOME", root.join("state"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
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
        support::answered(child, input)
    }

    fn run(&self, turns: Vec<Turn>, args: &[&str], input: &str) -> Run {
        let provider = ScriptedProvider::start(turns);
        let mut all = vec!["--permission-mode", "auto", "--allow-unsandboxed"];
        all.extend(args);
        let output = self.rune(&provider.base_url(), &all, input);
        let requests = provider
            .requests()
            .iter()
            .map(|request| serde_json::from_str(&request.body).expect("a JSON body"))
            .collect();
        Run { requests, output }
    }

    /// A headless run of one command for each entry.
    fn ask(&self, commands: &[&str], extra: &[&str]) -> Run {
        let mut turns: Vec<Turn> = commands
            .iter()
            .enumerate()
            .map(|(index, command)| {
                let arguments = json!({ "action": "run", "command": command });
                Turn::call(&format!("c{index}"), "shell", &arguments.to_string())
            })
            .collect();
        turns.push(Turn::text("done"));
        // A run that changed files is asked once to check them.
        turns.push(Turn::text("nothing checks it"));
        let mut args = vec!["ask", "--json"];
        args.extend(extra);
        args.push("Tidy up.");
        self.run(turns, &args, "")
    }

    /// Runs `rune session restore last` with these arguments.
    fn restore(&self, args: &[&str]) -> String {
        let mut all = vec!["session", "restore", "last"];
        all.extend(args);
        let output = self.rune("http://127.0.0.1:9/v1", &all, "");
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }
}

#[test]
fn a_removed_file_comes_back_byte_for_byte() {
    let project = Project::new();
    let run = project.ask(&["rm tracked.bin notes.txt"], &[]);
    assert_eq!(run.reviews(), 0, "{}", run.stderr());
    assert_eq!(project.read("tracked.bin"), None, "{}", run.result("c0"));
    assert_eq!(project.read("notes.txt"), None);

    let taken = run.checkpoints();
    assert_eq!(taken.len(), 1, "{}", run.stderr());
    let shown = project.restore(&["--checkpoint", &taken[0]]);
    assert_eq!(
        shown.lines().next(),
        Some(format!("restored the workspace to checkpoint {}", taken[0]).as_str())
    );
    assert_eq!(project.read("tracked.bin").as_deref(), Some(TRACKED));
    assert_eq!(project.read("notes.txt").as_deref(), Some(NOTES));
}

#[test]
fn nothing_changed_before_the_first_removal_so_the_turn_can_be_undone_whole() {
    let project = Project::new();
    project.ask(&["ls", "rm tracked.bin"], &[]);
    assert_eq!(project.read("tracked.bin"), None);
    project.restore(&["--turn", "1"]);
    assert_eq!(project.read("tracked.bin").as_deref(), Some(TRACKED));
}

#[test]
fn an_ignored_file_is_not_removed_and_the_refusal_says_why() {
    let project = Project::new();
    let run = project.ask(&["rm secret.env", "rm tracked.bin && rm secret.env"], &[]);
    assert_eq!(run.reviews(), 0, "a model never clears a removal");
    assert!(project.read("secret.env").is_some());
    assert!(project.read("tracked.bin").is_some(), "the line runs whole");
    for id in ["c0", "c1"] {
        assert!(
            run.result(id)
                .contains("git ignores `secret.env`, so no checkpoint holds it"),
            "{}",
            run.result(id)
        );
    }
}

#[test]
fn a_file_the_run_created_can_be_deleted_and_brought_back() {
    let project = Project::new();
    let turns = vec![
        Turn::call(
            "write",
            "write_file",
            r#"{"path":"draft.txt","content":"a draft\n"}"#,
        ),
        Turn::call(
            "remove",
            "shell",
            r#"{"action":"run","command":"rm draft.txt"}"#,
        ),
        Turn::text("done"),
        Turn::text("nothing checks it"),
    ];
    let run = project.run(turns, &["ask", "--json", "Create it, then delete it."], "");
    assert_eq!(run.reviews(), 0, "{}", run.stderr());
    assert_eq!(project.read("draft.txt"), None, "{}", run.result("remove"));
    let taken = run.checkpoints();
    assert_eq!(taken.len(), 1, "{}", run.stderr());
    project.restore(&["--checkpoint", &taken[0]]);
    assert_eq!(
        project.read("draft.txt").as_deref(),
        Some(b"a draft\n".as_slice())
    );
}

#[test]
fn a_file_is_replaced_and_moved_without_a_question() {
    let project = Project::new();
    let run = project.ask(
        &[
            "echo new > notes.txt",
            "mv notes.txt moved.txt && mkdir out",
        ],
        &[],
    );
    assert_eq!(run.reviews(), 0, "{}", run.stderr());
    assert_eq!(project.read("notes.txt"), None, "{}", run.result("c1"));
    assert!(project.read("moved.txt").is_some());
    assert!(project.path("out").is_dir());
    // The second command destroys what the first one wrote, which the first
    // checkpoint does not hold.
    let taken = run.checkpoints();
    assert_eq!(taken.len(), 2, "{}", run.stderr());
    project.restore(&["--checkpoint", &taken[0]]);
    assert_eq!(project.read("notes.txt").as_deref(), Some(NOTES));
    assert_eq!(project.read("moved.txt"), None);
}

#[test]
fn a_file_git_would_store_changed_is_removed_and_comes_back_as_it_was() {
    let project = Project::new();
    std::fs::write(project.path(".gitattributes"), "*.txt text eol=lf\n").expect("attributes");
    std::fs::write(project.path("notes.txt"), "one\r\ntwo\r\n").expect("file");
    let run = project.ask(&["rm notes.txt"], &[]);
    assert_eq!(project.read("notes.txt"), None, "{}", run.result("c0"));
    project.restore(&["--turn", "1"]);
    assert_eq!(
        project.read("notes.txt").as_deref(),
        Some(b"one\r\ntwo\r\n".as_slice())
    );
}

#[test]
fn a_repository_without_a_commit_does_not_end_undo() {
    let project = Project::new();
    let inside = project.path("demo");
    std::fs::create_dir(&inside).expect("folder");
    git(&inside, &["init", "-q"]);
    std::fs::write(inside.join("draft.txt"), "a draft\n").expect("file");
    let write = r#"{"path":"new.txt","content":"new\n"}"#;
    let run = project.run(
        vec![
            Turn::call("write", "write_file", write),
            Turn::text("done"),
            Turn::text("nothing checks it"),
        ],
        &["--accessible"],
        "Write it.\n/undo\n/quit\n",
    );
    let shown = String::from_utf8_lossy(&run.output.stdout);
    assert!(shown.contains("deleted new.txt"), "{shown}");
    assert!(!shown.contains("checkpoint failed"), "{shown}");
    assert_eq!(project.read("new.txt"), None, "{shown}");
    // No checkpoint holds what is in there, so a command may not remove it.
    let run = project.ask(&["rm demo/draft.txt"], &[]);
    assert!(project.read("demo/draft.txt").is_some());
    assert!(
        run.result("c0")
            .contains("`demo/draft.txt` is too large for a checkpoint or cannot be read for one"),
        "{}",
        run.result("c0")
    );
}

/// The name of a file, what it holds and what a command turns it into.
type Edited = (&'static str, Vec<u8>, Vec<u8>);

/// A project whose attributes make git store none of its files as they are:
/// with other line endings, in another encoding, as a pointer.
fn converted() -> (Project, Vec<Edited>) {
    fn wide(text: &str) -> Vec<u8> {
        std::iter::once(0xfeff)
            .chain(text.encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect()
    }
    let project = Project::new();
    let attributes = "* text=auto\n*.bat text eol=crlf\n\
                      *.rc text working-tree-encoding=UTF-16LE-BOM\n*.psd filter=large -text\n";
    std::fs::write(project.path(".gitattributes"), attributes).expect("attributes");
    let files = vec![
        (
            "dos.txt",
            b"one\r\ntwo\r\n".to_vec(),
            b"one\r\n2\r\n".to_vec(),
        ),
        ("run.bat", b"echo 1\r\n".to_vec(), b"echo 2\r\n".to_vec()),
        ("app.rc", wide("one\r\n"), wide("two\r\n")),
        ("art.psd", vec![0, 1, 13, 10], vec![0, 2, 13, 10]),
    ];
    std::fs::create_dir(project.path("new")).expect("folder");
    for (name, before, after) in &files {
        std::fs::write(project.path(name), before).expect("file");
        std::fs::write(project.path("new").join(name), after).expect("file");
    }
    let work = project.path("");
    let clean = "filter.large.clean=git hash-object --stdin";
    git(&work, &["-c", clean, "add", "-A"]);
    git(&work, &["-c", clean, "commit", "-qm", "converted"]);
    (project, files)
}

#[test]
fn undo_and_redo_give_back_the_bytes_whatever_the_attributes_say() {
    for (undone, input) in [
        (true, "Go.\n/undo\n/quit\n"),
        (false, "Go.\n/undo\n/redo\n/quit\n"),
    ] {
        let (project, files) = converted();
        let copy = r#"{"action":"run","command":"cp new/* ."}"#;
        let provider = ScriptedProvider::start(vec![
            Turn::call("copy", "shell", copy),
            Turn::text("done"),
            Turn::text("nothing checks it"),
        ]);
        let free = [
            "--permission-mode",
            "full-access",
            "--allow-unsandboxed",
            "--accessible",
        ];
        let output = project.rune(&provider.base_url(), &free, input);
        let shown = String::from_utf8_lossy(&output.stdout);
        for (name, before, after) in &files {
            assert!(shown.contains(&format!("restored {name}")), "{shown}");
            let expected = if undone { before } else { after };
            assert_eq!(
                project.read(name).as_ref(),
                Some(expected),
                "{name}\n{shown}"
            );
        }
    }
}

#[test]
fn redo_can_go_over_changes_made_outside() {
    let project = Project::new();
    let write = |text: &str| {
        let arguments = json!({"path": "draft.py", "content": text}).to_string();
        [
            Turn::call(text, "write_file", &arguments),
            Turn::text("done"),
            Turn::text("nothing checks it"),
        ]
    };
    project.run(
        [write("first"), write("second")].concat(),
        &["--accessible"],
        "One.\nTwo.\n/undo\n/quit\n",
    );
    assert_eq!(
        project.read("draft.py").as_deref(),
        Some(b"first".as_slice())
    );
    for name in ["notes.txt", "draft.py"] {
        std::fs::write(project.path(name), "from another editor").expect("file");
    }

    let go_on = ["--accessible", "resume", "last"];
    let refused = project.run(Vec::new(), &go_on, "/redo\n/quit\n");
    let shown = String::from_utf8_lossy(&refused.output.stdout);
    // The other file is not the session's, and stays without a word.
    assert!(shown.contains("M draft.py"), "{shown}");
    assert!(!shown.contains("notes.txt"), "{shown}");
    assert!(shown.contains("run /redo confirm"), "{shown}");
    assert!(!shown.contains("/undo confirm"), "{shown}");
    assert_eq!(
        project.read("draft.py").as_deref(),
        Some(b"from another editor".as_slice())
    );

    let done = project.run(Vec::new(), &go_on, "/redo confirm\n/quit\n");
    let shown = String::from_utf8_lossy(&done.output.stdout);
    assert!(
        shown.contains("restored the workspace to after turn 2"),
        "{shown}"
    );
    assert_eq!(
        project.read("draft.py").as_deref(),
        Some(b"second".as_slice())
    );
    assert_eq!(
        project.read("notes.txt").as_deref(),
        Some(b"from another editor".as_slice())
    );
}

#[test]
fn a_run_that_can_keep_no_checkpoint_removes_nothing() {
    let project = Project::new();
    let run = project.ask(&["rm tracked.bin"], &["--no-save"]);
    assert!(project.read("tracked.bin").is_some());
    assert!(
        run.result("c0").contains("--no-save has no checkpoints"),
        "{}",
        run.result("c0")
    );
    std::fs::remove_dir_all(project.path(".git")).expect("no repository");
    let run = project.ask(&["rm tracked.bin"], &[]);
    assert!(project.read("tracked.bin").is_some());
    assert!(
        run.result("c0").contains("no checkpoint can be made here"),
        "{}",
        run.result("c0")
    );
}

#[test]
fn a_run_with_checkpoints_uses_the_one_from_its_start() {
    let project = Project::new();
    let run = project.ask(&["rm tracked.bin"], &["--checkpoints"]);
    assert_eq!(project.read("tracked.bin"), None, "{}", run.result("c0"));
    assert!(run.checkpoints().is_empty(), "{}", run.stderr());
    let shown = project.restore(&["--turn", "1"]);
    assert_eq!(
        shown,
        "restored the workspace to before turn 1\nrestored tracked.bin +3 -0\n"
    );
    assert_eq!(project.read("tracked.bin").as_deref(), Some(TRACKED));
}

#[test]
fn a_session_removes_a_file_without_a_prompt_and_undo_brings_it_back() {
    let project = Project::new();
    let remove = r#"{"action":"run","command":"rm tracked.bin"}"#;
    let run = project.run(
        vec![
            Turn::call("remove", "shell", remove),
            Turn::text("done"),
            Turn::text("nothing checks it"),
        ],
        &["--accessible"],
        "Remove it.\n/undo\n/quit\n",
    );
    let shown = String::from_utf8_lossy(&run.output.stdout).into_owned();
    assert_eq!(run.reviews(), 0, "{shown}");
    assert!(!shown.contains("type y to run once"), "{shown}");
    assert!(
        !run.result("remove").contains("was not"),
        "{}",
        run.result("remove")
    );
    assert!(shown.contains("restored tracked.bin"), "{shown}");
    assert_eq!(project.read("tracked.bin").as_deref(), Some(TRACKED));
}

#[test]
fn a_session_still_asks_about_an_ignored_file_and_a_typed_removal() {
    let project = Project::new();
    let remove = r#"{"action":"run","command":"rm secret.env"}"#;
    let run = project.run(
        vec![
            Turn::call("remove", "shell", remove),
            Turn::text("done"),
            Turn::text("done"),
        ],
        &["--accessible"],
        "Remove it.\nn\n!rm tracked.bin\nn\n/quit\n",
    );
    let shown = String::from_utf8_lossy(&run.output.stdout).into_owned();
    assert!(shown.contains("why: git ignores `secret.env`"), "{shown}");
    assert!(shown.contains("why: undo covers"), "{shown}");
    assert!(project.read("secret.env").is_some());
    assert!(project.read("tracked.bin").is_some());
}

#[test]
fn a_checkpoint_id_that_names_none_is_refused() {
    let project = Project::new();
    project.ask(&["rm tracked.bin"], &[]);
    for (args, part) in [
        (
            vec!["--checkpoint", "0000000"],
            "this session has no checkpoint `0000000`",
        ),
        (vec!["--checkpoint", "0000000", "--turn", "1"], "give one"),
        (vec![], "--checkpoint <id>"),
    ] {
        let mut all = vec!["session", "restore", "last"];
        all.extend(args);
        let output = project.rune("http://127.0.0.1:9/v1", &all, "");
        assert!(!output.status.success(), "{all:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(part), "{all:?}: {stderr}");
    }
    assert_eq!(project.read("tracked.bin"), None);
}

#[test]
fn undo_keeps_what_git_ignores_after_a_turn_that_changed_the_rules() {
    let project = Project::new();
    std::fs::write(project.path(".gitignore"), "secret.env\ndata/\n").expect("file");
    std::fs::create_dir_all(project.path("data/deep")).expect("folder");
    std::fs::write(project.path("data/deep/app.db"), "rows\n").expect("file");
    let run = project.ask(
        &["echo target/ > .gitignore && echo made > made.txt"],
        &["--checkpoints"],
    );
    assert_eq!(
        project.read(".gitignore").as_deref(),
        Some(
            &b"target/
"[..]
        ),
        "{}",
        run.result("c0")
    );

    let kept = |shown: &str, verb: &str| {
        for name in ["secret.env", "data/deep/app.db"] {
            let line = format!("{verb} {name} as it is, since git ignores it there");
            assert!(shown.contains(&line), "{shown}");
        }
    };
    let preview = project.restore(&["--turn", "1", "--dry-run"]);
    kept(&preview, "keep");
    let shown = project.restore(&["--turn", "1"]);
    kept(&shown, "kept");
    assert!(shown.contains("deleted made.txt"), "{shown}");
    assert_eq!(project.read("made.txt"), None);
    assert_eq!(project.read("secret.env").as_deref(), Some(&b"KEY=1\n"[..]));
    let data = "data/deep/app.db";
    assert_eq!(project.read(data).as_deref(), Some(&b"rows\n"[..]));
    let rules = project.read(".gitignore").expect("the rules");
    assert_eq!(rules, b"secret.env\ndata/\n");
}

#[test]
fn undo_and_redo_leave_an_ignored_file_that_changed_in_between() {
    let project = Project::new();
    let rules = r#"{"action":"run","command":"echo target/ > .gitignore"}"#;
    let turns = vec![
        Turn::call("rules", "shell", rules),
        Turn::text("done"),
        Turn::text("nothing checks it"),
    ];
    let run = project.run(
        turns,
        &["--accessible"],
        "drop the rules
/undo
",
    );
    let shown = String::from_utf8_lossy(&run.output.stdout).into_owned();
    assert!(shown.contains("restored .gitignore"), "{shown}");
    assert!(shown.contains("kept secret.env as it is"), "{shown}");
    let secret = project.path("secret.env");
    assert_eq!(project.read("secret.env").as_deref(), Some(&b"KEY=1\n"[..]));
    // Undone, it is ignored again, so no checkpoint has what is written now.
    std::fs::write(&secret, "KEY=2\n").expect("file");
    let resume = ["--accessible", "resume", "last"];
    let run = project.run(Vec::new(), &resume, "/redo\n");
    let shown = String::from_utf8_lossy(&run.output.stdout).into_owned();
    let rules = project.read(".gitignore").expect("the rules");
    assert_eq!(
        rules,
        b"target/
",
        "{shown}"
    );
    assert_eq!(project.read("secret.env").as_deref(), Some(&b"KEY=2\n"[..]));
    assert!(shown.contains("kept secret.env as it is"), "{shown}");
}

#[cfg(unix)]
#[test]
fn a_restored_file_is_readable_by_whoever_could_read_it_before() {
    use std::os::unix::fs::PermissionsExt as _;
    let project = Project::new();
    let mode = |name: &str| {
        let meta = std::fs::metadata(project.path(name)).expect("the file");
        meta.permissions().mode() & 0o777
    };
    std::fs::create_dir(project.path("closed")).expect("folder");
    let files = [
        ("own.txt", 0o600),
        ("shared.txt", 0o664),
        ("tool.sh", 0o700),
        ("plain.txt", 0o644),
        ("closed/inside.txt", 0o644),
    ];
    let set = |name: &str, mode: u32| {
        std::fs::set_permissions(project.path(name), std::fs::Permissions::from_mode(mode))
            .expect("mode");
    };
    for (name, bits) in files {
        std::fs::write(project.path(name), "one\n").expect("file");
        set(name, bits);
    }
    set("closed", 0o700);
    for command in [
        // Changed where they are, and removed.
        "for f in own.txt shared.txt tool.sh plain.txt; do echo two > $f; done",
        "rm -r own.txt shared.txt tool.sh plain.txt closed",
    ] {
        let all = ["--checkpoints", "--permission-mode", "full-access"];
        project.ask(&[command], &all);
        assert_ne!(project.read("own.txt").as_deref(), Some(&b"one\n"[..]));
        project.restore(&["--turn", "1"]);
        for (name, bits) in files {
            assert_eq!(project.read(name).as_deref(), Some(&b"one\n"[..]), "{name}");
            // Of a file that is gone the mode comes from the checkpoint.
            assert_eq!(mode(name), bits, "{name} after {command}");
        }
        assert_eq!(mode("closed"), 0o700, "after {command}");
    }
}

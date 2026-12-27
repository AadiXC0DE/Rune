//! What undo does to files that are not only the turn's own, and what it says of those
//! it cannot put back. Through the program itself, as a run and what is done after it.

#![allow(clippy::expect_used, clippy::indexing_slicing, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::{Value, json};

fn git(folder: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .args(args)
        .current_dir(folder)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .output()
        .expect("git runs");
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

/// A repository in a folder of its own, and what Rune keeps beside it.
struct Project {
    dir: tempfile::TempDir,
    session: std::sync::Mutex<String>,
}

impl Project {
    /// With these files, of which git ignores `*.local`, `data/` and `*.out`.
    fn new(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().expect("directory");
        let project = Self {
            dir,
            session: std::sync::Mutex::default(),
        };
        std::fs::create_dir(project.path("")).expect("workspace");
        let state = project.dir.path().join("state");
        std::fs::create_dir(&state).expect("state");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).expect("mode");
        }
        git(&project.path(""), &["init", "-q"]);
        project.write(".gitignore", "*.local\ndata/\n*.out\n");
        for (name, text) in files {
            project.write(name, text);
        }
        git(&project.path(""), &["add", "-A"]);
        git(&project.path(""), &["commit", "-qm", "init"]);
        project
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join("work").join(name)
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.path(name);
        std::fs::create_dir_all(path.parent().expect("folder")).expect("folders");
        std::fs::write(path, text).expect("file");
    }

    fn read(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.path(name)).ok()
    }

    fn rune(&self, provider: &str, args: &[&str]) -> Output {
        let root = self.dir.path();
        Command::new(env!("CARGO_BIN_EXE_rune"))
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
            .output()
            .expect("rune")
    }

    /// Runs one turn of these replies. `meanwhile` is what somebody else does once the
    /// provider has been asked for the reply after `so_many`, which has to wait for it.
    fn turn_beside(&self, replies: Vec<Turn>, so_many: usize, meanwhile: impl FnOnce()) -> Output {
        let provider = ScriptedProvider::start(replies);
        let output = std::thread::scope(|scope| {
            let session = self.session.lock().expect("id").clone();
            let provider = &provider;
            let run = scope.spawn(move || {
                let mut args = vec!["--permission-mode", "full-access", "ask", "--checkpoints"];
                if !session.is_empty() {
                    args.extend(["--resume", session.as_str()]);
                }
                args.extend(["--json", "go"]);
                self.rune(&provider.base_url(), &args)
            });
            while provider.request_count() <= so_many && !run.is_finished() {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            meanwhile();
            run.join().expect("ran")
        });
        let result: Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("a JSON result: {error}: {output:?}"));
        let id = result["session_id"].as_str().expect("an id");
        id.clone_into(&mut self.session.lock().expect("id"));
        output
    }

    fn turn(&self, replies: Vec<Turn>) -> Output {
        self.turn_beside(replies, 0, || {})
    }

    /// Puts the files back to before the first turn.
    fn restore(&self, more: &[&str]) -> Value {
        let session = self.session.lock().expect("id");
        let mut args = vec![
            "session",
            "restore",
            session.as_str(),
            "--turn",
            "1",
            "--json",
        ];
        args.extend(more);
        let output = self.rune("http://127.0.0.1:9", &args);
        serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("a JSON result: {error}: {output:?}"))
    }
}

fn edit(id: &str, path: &str, old: &str, new: &str) -> Turn {
    let arguments = json!({ "path": path, "old_string": old, "new_string": new });
    Turn::call(id, "edit_file", &arguments.to_string())
}

fn shell(id: &str, command: &str) -> Turn {
    let arguments = json!({ "action": "run", "command": command });
    Turn::call(id, "shell", &arguments.to_string())
}

/// A reply that takes its time, in which somebody else saves files.
fn slowly(reply: Turn) -> Turn {
    Turn {
        delay_ms: 3_000,
        ..reply
    }
}

/// The paths of a list in what a restore says.
fn paths(result: &Value, list: &str) -> Vec<String> {
    let listed = result[list].as_array().into_iter().flatten();
    let paths = listed.filter_map(|file| file["path"].as_str());
    paths.map(str::to_owned).collect()
}

/// A command in the turn made everything the turn's own, whoever had saved it.
#[test]
fn a_file_saved_after_the_turn_changed_it_is_asked_about_though_a_command_ran() {
    let project = Project::new(&[
        ("app.py", "one\n"),
        ("notes.txt", "n\n"),
        ("a.local", "v0\n"),
    ]);
    project.turn_beside(
        vec![
            edit("1", "app.py", "one", "two"),
            edit("2", "a.local", "v0", "v1"),
            slowly(shell("3", "echo made > made.txt")),
            Turn::text("Done."),
        ],
        2,
        || {
            project.write("app.py", "mine too\n");
            project.write("a.local", "mine\n");
            project.write("notes.txt", "mine as well\n");
        },
    );
    let mine = || {
        assert_eq!(project.read("app.py").as_deref(), Some("mine too\n"));
        assert_eq!(project.read("a.local").as_deref(), Some("mine\n"));
        assert_eq!(project.read("made.txt").as_deref(), Some("made\n"));
    };
    mine();
    let asked = project.restore(&[]);
    assert_eq!(asked["outside_changes"], true, "{asked}");
    assert_eq!(paths(&asked, "changes"), ["app.py", "a.local"], "{asked}");
    mine();
    let done = project.restore(&["--force"]);
    assert_eq!(done["outside_changes"], Value::Null, "{done}");
    assert_eq!(project.read("app.py").as_deref(), Some("one\n"));
    assert_eq!(project.read("a.local").as_deref(), Some("v0\n"));
    assert_eq!(project.read("made.txt"), None);
    // Only its owner touched it, at a time no command ran.
    assert_eq!(project.read("notes.txt").as_deref(), Some("mine as well\n"));
}

/// What a command did to a file after a tool is no reason to ask.
#[test]
fn what_commands_do_to_files_of_the_turn_goes_back_unasked() {
    let project = Project::new(&[("app.py", "one\n"), ("b.py", "b\n"), ("a.local", "v0\n")]);
    project.turn(vec![
        edit("1", "app.py", "one", "two"),
        edit("2", "a.local", "v0", "v1"),
        edit("3", "b.py", "b", "bb"),
        shell("4", "echo formatted > app.py; echo v2 > a.local; rm b.py"),
        shell("5", "mkdir -p deep && mv app.py deep/app.py"),
        Turn::text("Done."),
    ]);
    let done = project.restore(&[]);
    assert_eq!(done["outside_changes"], Value::Null, "{done}");
    assert_eq!(done["not_restored"], Value::Null, "{done}");
    for (name, text) in [("app.py", "one\n"), ("b.py", "b\n"), ("a.local", "v0\n")] {
        assert_eq!(project.read(name).as_deref(), Some(text), "{done}");
    }
    assert!(!project.path("deep").exists());
}

/// Two sessions in one folder: a command of the one ran while the other changed files.
#[test]
fn what_another_session_changed_meanwhile_is_not_taken_back() {
    let project = Project::new(&[("app.py", "one\n"), ("b.py", "b0\n"), ("a.local", "v0\n")]);
    let other = ScriptedProvider::start(vec![
        edit("1", "b.py", "b0", "B1"),
        edit("2", "a.local", "vA", "vB"),
        Turn::text("Done."),
        // Asked to check its work.
        Turn::text("Done."),
    ]);
    // It ends once the other session is through.
    let wait = "until [ -e through.out ]; do sleep 0.1; done";
    project.turn_beside(
        vec![
            edit("1", "app.py", "one", "A1"),
            edit("2", "a.local", "v0", "vA"),
            shell("3", wait),
            Turn::text("Done."),
        ],
        2,
        || {
            // Once the command runs, which began after both edits.
            let args = [
                "--permission-mode",
                "full-access",
                "ask",
                "--checkpoints",
                "go",
            ];
            let output = project.rune(&other.base_url(), &args);
            project.write("through.out", "");
            assert!(output.status.success(), "{output:?}");
        },
    );
    assert_eq!(project.read("b.py").as_deref(), Some("B1\n"));
    let asked = project.restore(&[]);
    assert_eq!(asked["outside_changes"], true, "{asked}");
    assert_eq!(paths(&asked, "changes"), ["a.local"], "{asked}");
    let done = project.restore(&["--force"]);
    assert_eq!(project.read("app.py").as_deref(), Some("one\n"), "{done}");
    assert_eq!(project.read("a.local").as_deref(), Some("v0\n"));
    assert_eq!(project.read("b.py").as_deref(), Some("B1\n"));
}

/// Says a folder of links to `to` at `from`, as far as this system lets anybody make one.
fn link(to: &Path, from: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(to, from).expect("a link");
    #[cfg(windows)]
    {
        let plain = |path: &Path| path.to_str().expect("text").replace('/', "\\");
        let made = Command::new("cmd")
            .args(["/c", "mklink", "/J", &plain(from), &plain(to)])
            .output()
            .expect("cmd runs");
        assert!(made.status.success(), "{made:?}");
    }
}

/// It said that the workspace was restored, and the folder was gone for good.
#[test]
fn a_folder_that_was_removed_comes_back_but_for_what_is_named() {
    let project = Project::new(&[("app.py", "one\n"), ("real/x.txt", "x\n")]);
    project.write("data/mine.txt", "notes\n");
    project.write("data/deep/more.txt", "more\n");
    project.write("data/repo/work.py", "work\n");
    git(&project.path("data/repo"), &["init", "-q"]);
    link(&project.path("real"), &project.path("data/ln"));
    let output = project.turn(vec![
        shell("1", "rm -rf data; echo q > app.py"),
        Turn::text("Done."),
    ]);
    // Said as the turn ends, while there may be another copy.
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains("undo does not cover data/"), "{said}");
    assert!(
        said.contains("data/repo/ (it is a repository of its own)"),
        "{said}"
    );
    assert!(!project.path("data").exists());

    let done = project.restore(&[]);
    assert_eq!(project.read("app.py").as_deref(), Some("one\n"), "{done}");
    assert_eq!(project.read("data/mine.txt").as_deref(), Some("notes\n"));
    assert_eq!(
        project.read("data/deep/more.txt").as_deref(),
        Some("more\n")
    );
    let mut missed = paths(&done, "not_restored");
    missed.sort();
    // Windows lets only some users make a link, so there it is named.
    if cfg!(windows) {
        assert_eq!(missed, ["data/ln", "data/repo/"], "{done}");
        assert!(std::fs::symlink_metadata(project.path("data/ln")).is_err());
    } else {
        assert_eq!(missed, ["data/repo/"], "{done}");
        let link = std::fs::symlink_metadata(project.path("data/ln")).expect("the link");
        assert!(link.is_symlink());
    }
    assert_eq!(project.read("real/x.txt").as_deref(), Some("x\n"));
}

/// Its files came back in a folder of that name, which no longer led anywhere.
#[test]
fn a_link_that_was_removed_does_not_come_back_as_a_folder_of_copies() {
    let project = Project::new(&[("app.py", "one\n"), ("real/x.txt", "x\n")]);
    link(&project.path("real"), &project.path("jn"));
    git(&project.path(""), &["add", "-A"]);
    project.turn(vec![
        edit("1", "jn/x.txt", "x", "changed"),
        shell("2", "rm -rf jn; echo q > app.py"),
        Turn::text("Done."),
    ]);
    assert_eq!(project.read("real/x.txt").as_deref(), Some("changed\n"));
    assert!(std::fs::symlink_metadata(project.path("jn")).is_err());
    let done = project.restore(&[]);
    assert_eq!(done["outside_changes"], Value::Null, "{done}");
    // The file the link led to was changed by its name through the link.
    assert_eq!(project.read("real/x.txt").as_deref(), Some("x\n"), "{done}");
    assert_eq!(project.read("app.py").as_deref(), Some("one\n"));
    match std::fs::symlink_metadata(project.path("jn")) {
        Ok(link) => assert!(link.is_symlink(), "{done}"),
        Err(_) => assert_eq!(paths(&done, "not_restored"), ["jn"], "{done}"),
    }
}

/// What git ignores was left where a command had moved it, and nothing said so.
#[test]
fn a_folder_that_was_moved_leaves_nothing_behind() {
    let project = Project::new(&[("d/t.txt", "t\n"), ("app.py", "one\n")]);
    project.write("d/k.local", "k\n");
    project.turn(vec![
        shell("1", "mv d e; echo log > new.out; mkdir empty"),
        Turn::text("Done."),
    ]);
    assert_eq!(project.read("e/k.local").as_deref(), Some("k\n"));
    let done = project.restore(&[]);
    assert_eq!(done["outside_changes"], Value::Null, "{done}");
    assert_eq!(done["not_restored"], Value::Null, "{done}");
    assert_eq!(project.read("d/k.local").as_deref(), Some("k\n"));
    assert_eq!(project.read("d/t.txt").as_deref(), Some("t\n"));
    assert!(!project.path("e").exists() && !project.path("new.out").exists());
}

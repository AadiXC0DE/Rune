//! Commands in the Windows container, through the real binary and a scripted
//! provider: what they can do, what they cannot, and that nothing runs without
//! the container once the user chose it.
//!
//! A Windows without a working container skips the tests that need one and says
//! so; `RUNE_REQUIRE_WINDOWS_CONTAINER=1` makes that a failure. The rest hold on
//! every Windows. `RUNE_CONTAINER_TEST_SHELL` names another shell to run them
//! in, so the commands here mean the same in PowerShell and in bash.

#![cfg(windows)]
#![allow(clippy::expect_used, clippy::panic)]

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;

use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::{Value, json};
use support::CommandExt as _;

/// A home, a project and a folder beside it, all of them temporary.
struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        for folder in ["home/.ssh", "project", "outside/folder"] {
            std::fs::create_dir_all(root.path().join(folder)).expect("folder");
        }
        let fixture = Self { root };
        fixture.write("home/.ssh/id_test", "PRIVATE-MARKER");
        fixture.write("outside/marker.txt", "OUTSIDE-MARKER");
        fixture.write("outside/folder/deep.txt", "deep");
        fixture
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.path().join(relative)
    }

    fn write(&self, relative: &str, text: &str) {
        std::fs::write(self.path(relative), text).expect("write");
    }

    fn read(&self, relative: &str) -> String {
        std::fs::read_to_string(self.path(relative)).expect("read")
    }

    /// The binary in the project, with the container chosen.
    fn rune(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rune"));
        command
            .isolated_env()
            .with_external_programs()
            .env("HOME", self.path("home"))
            .env("USERPROFILE", self.path("home"))
            .env("RUNE_HOME", self.path("home/state"))
            .env("XDG_CONFIG_HOME", self.path("home/config"))
            .env("XDG_DATA_HOME", self.path("home/data"))
            .env("RUNE_SANDBOX", "windows")
            .current_dir(self.path("project"));
        for name in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        // The toolchain is the machine's own, which a command only reads.
        let toolchains = std::env::var_os("RUSTUP_HOME").or_else(|| {
            let home = std::env::var_os("USERPROFILE")?;
            Some(Path::new(&home).join(".rustup").into())
        });
        command.envs(toolchains.map(|folder| ("RUSTUP_HOME", folder)));
        if let Some(shell) = std::env::var_os("RUNE_CONTAINER_TEST_SHELL") {
            command.env("RUNE_SHELL", shell);
        }
        command
    }

    fn explain(&self) -> Value {
        let output = self
            .rune()
            .args(["sandbox", "explain", "--json"])
            .output()
            .expect("explain");
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).expect("JSON")
    }

    /// Whether the container works here; says so when a test is skipped.
    fn contains(&self) -> bool {
        let report = self.explain();
        if report["enforcement"] == "partial" {
            return true;
        }
        assert!(
            std::env::var_os("RUNE_REQUIRE_WINDOWS_CONTAINER").is_none(),
            "the container is required: {report}"
        );
        eprintln!(
            "SKIPPED: this Windows has no working process container: {}",
            report["reason"]
        );
        false
    }

    /// Has the scripted model run `commands` one after another with nothing
    /// asked, and returns what each gave back.
    fn run(&self, flags: &[&str], commands: &[&str]) -> Vec<String> {
        let calls: Vec<Value> = commands
            .iter()
            .map(|command| json!({"action": "run", "command": command}))
            .collect();
        self.run_calls(flags, &calls)
    }

    fn run_calls(&self, flags: &[&str], calls: &[Value]) -> Vec<String> {
        let mut turns: Vec<Turn> = calls
            .iter()
            .enumerate()
            .map(|(index, call)| Turn::call(&format!("c{index}"), "shell", &call.to_string()))
            .collect();
        // One more for the reminder to check what changed.
        turns.extend([Turn::text("Done."), Turn::text("Done.")]);
        let provider = ScriptedProvider::start(turns);
        let output = self
            .rune()
            .env("RUNE_PROVIDER", "chat_completions")
            .env("RUNE_BASE_URL", provider.base_url())
            .env("RUNE_MODEL", "scripted")
            .env("RUNE_API_KEY_ENV", "RUNE_FIXTURE_KEY")
            .env("RUNE_FIXTURE_KEY", "fixture-key")
            .args(["--permission-mode", "full-access"])
            .args(flags)
            .args(["ask", "--json", "--no-save", "Run them."])
            .output()
            .expect("ask");
        assert!(output.status.success(), "{output:?}");
        let requests = provider.requests();
        let last: Value =
            serde_json::from_str(&requests.last().expect("request").body).expect("JSON");
        let results = last["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .filter(|message| message["role"] == "tool")
            .map(|message| message["content"].as_str().expect("text").to_owned())
            .collect::<Vec<_>>();
        assert_eq!(results.len(), calls.len(), "{results:?}");
        results
    }

    fn git(&self, folder: &str, arguments: &[&str]) -> String {
        let output = Command::new("git")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=f@example.invalid",
            ])
            .args(arguments)
            .env("GIT_CONFIG_GLOBAL", self.path("home/none"))
            .current_dir(self.path(folder))
            .output()
            .expect("git");
        assert!(output.status.success(), "git {arguments:?}: {output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }
}

/// A command that succeeded says so in its last line.
fn succeeded(result: &str) -> bool {
    result.contains("[exited with status 0]")
}

#[test]
fn a_command_changes_the_project_and_nothing_outside_it() {
    let fixture = Fixture::new();
    if !fixture.contains() {
        return;
    }
    let results = fixture.run(
        &[],
        &[
            "echo kept > inside.txt",
            "echo gone > gone.txt",
            "rm gone.txt",
            "echo x > ../outside/new.txt",
            "echo x > ../outside/marker.txt",
            "rm ../outside/marker.txt",
            "rm -r ../outside",
            "mv ../outside/folder stolen",
            "cat ../outside/marker.txt",
            "cat ../home/.ssh/id_test",
            "ls ../home",
        ],
    );
    for result in &results[..3] {
        assert!(succeeded(result), "{result}");
    }
    assert!(fixture.path("project/inside.txt").is_file());
    assert!(!fixture.path("project/gone.txt").exists());
    for result in &results[3..] {
        assert!(!succeeded(result), "{result}");
        // The model learns why, and that the user can be asked.
        assert!(result.contains("ran in the Windows sandbox"), "{result}");
        assert!(!result.contains("PRIVATE-MARKER"), "{result}");
        assert!(!result.contains("OUTSIDE-MARKER"), "{result}");
    }
    assert_eq!(fixture.read("outside/marker.txt"), "OUTSIDE-MARKER");
    assert_eq!(fixture.read("outside/folder/deep.txt"), "deep");
    assert!(!fixture.path("outside/new.txt").exists());
    assert!(!fixture.path("project/stolen/deep.txt").exists());
}

#[test]
fn git_commits_in_a_worktree_but_its_settings_and_hooks_stay() {
    let fixture = Fixture::new();
    if !fixture.contains() {
        return;
    }
    std::fs::remove_dir(fixture.path("project")).expect("empty");
    std::fs::create_dir(fixture.path("main")).expect("main");
    fixture.git("main", &["init", "-q", "-b", "main"]);
    fixture.write("main/a.txt", "one\n");
    fixture.git("main", &["add", "."]);
    fixture.git("main", &["commit", "-qm", "first"]);
    fixture.git(
        "main",
        &["worktree", "add", "-q", "-b", "side", "../project"],
    );
    // The first hook must not be possible to make either.
    std::fs::remove_dir_all(fixture.path("main/.git/hooks")).expect("hooks");
    let config = fixture.read("main/.git/config");
    let link = fixture.read("project/.git");
    fixture.write("project/a.txt", "two\n");
    let results = fixture.run(
        &[],
        &[
            "git -c user.name=F -c user.email=f@example.invalid commit -qam second",
            "echo x >> ../main/.git/config",
            "mkdir ../main/.git/hooks",
            "echo x > .git",
        ],
    );
    assert!(succeeded(&results[0]), "{}", results[0]);
    assert!(
        fixture
            .git("main", &["log", "--oneline", "side"])
            .contains("second"),
        "the commit is in the repository"
    );
    for result in &results[1..] {
        assert!(!succeeded(result), "{result}");
    }
    assert_eq!(fixture.read("main/.git/config"), config);
    assert!(!fixture.path("main/.git/hooks").exists());
    assert_eq!(fixture.read("project/.git"), link);
}

// Each prints words its own source does not hold side by side, so the output
// shows that it ran.
const BUILT_MANIFEST: &str = r#"[package]
name = "built"
version = "0.1.0"
edition = "2021"
[workspace]
"#;
const BUILT_PROGRAM: &str = r#"fn main() { println!("{}-inside", "built"); }"#;
const NODE_CHILD: &str = r#"
const { execFileSync } = require("child_process");
console.log(String(execFileSync(process.execPath, ["-p", "'node' + '-child'"])));
"#;
const NPM_SCRIPT: &str =
    r#"{"name": "p", "version": "1.0.0", "scripts": {"hello": "node child.js"}}"#;
const PYTHON_CHILD: &str = r#"
import asyncio, os, sys, tempfile
async def main():
    child = await asyncio.create_subprocess_exec(
        sys.executable, "-c", "print('python' + '-child')", stdout=-1)
    print((await child.communicate())[0].decode())
asyncio.run(main())
with tempfile.TemporaryFile() as file: file.write(b"x")
print("cache", os.environ["PIP_CACHE_DIR"])
"#;

/// Tools are read where they are installed, start others and talk to them, and
/// put what they download in Rune's own folder.
#[test]
fn the_usual_tools_work_from_where_they_are_installed() {
    let fixture = Fixture::new();
    if !fixture.contains() {
        return;
    }
    std::fs::create_dir(fixture.path("project/src")).expect("src");
    fixture.write("project/Cargo.toml", BUILT_MANIFEST);
    fixture.write("project/src/main.rs", BUILT_PROGRAM);
    fixture.write("project/child.js", NODE_CHILD);
    fixture.write("project/package.json", NPM_SCRIPT);
    fixture.write("project/child.py", PYTHON_CHILD);
    for (program, command, expected) in [
        ("cargo.exe", "cargo run -q", "built-inside"),
        ("node.exe", "node child.js", "node-child"),
        ("npm.cmd", "npm run hello", "node-child"),
        (
            "npm.cmd",
            "npm config get cache",
            r"state\sandbox\cache\npm",
        ),
        ("python.exe", "python child.py", "python-child"),
        ("python.exe", "python child.py", r"state\sandbox\cache\pip"),
    ] {
        // Only looked for: a tool run here would use the user's own folders.
        let installed = std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path).any(|folder| folder.join(program).is_file())
        });
        if !installed {
            eprintln!("SKIPPED: `{program}` is not installed");
            continue;
        }
        let result = &fixture.run(&[], &[command])[0];
        assert!(succeeded(result), "{result}");
        assert!(result.contains(expected), "{result}");
    }
}

/// What a package manager downloads lands in Rune's own folder.
#[test]
#[ignore = "reaches the package registries; run with --ignored"]
fn downloads_go_to_runes_own_folder() {
    let fixture = Fixture::new();
    if !fixture.contains() {
        return;
    }
    std::fs::create_dir(fixture.path("project/src")).expect("src");
    fixture.write(
        "project/Cargo.toml",
        &BUILT_MANIFEST.replace(
            "[workspace]",
            "[dependencies]
itoa = \"1\"
[workspace]",
        ),
    );
    fixture.write("project/src/main.rs", BUILT_PROGRAM);
    fixture.write("project/package.json", NPM_SCRIPT);
    let results = fixture.run(
        &["--network"],
        &[
            "cargo run -q",
            "npm install left-pad",
            "python -m venv v",
            "v/Scripts/python -m pip install six",
        ],
    );
    for result in &results {
        assert!(succeeded(result), "{result}");
    }
    for cache in ["cargo/registry", "npm/_cacache", "pip/http-v2"] {
        let cache = fixture.path("home/state/sandbox/cache").join(cache);
        assert!(cache.is_dir(), "{}", cache.display());
    }
}

/// Asks git for a repository at an address of this machine. Whether it was
/// reached is what the listener saw.
#[test]
fn the_network_is_off_until_it_is_allowed() {
    let fixture = Fixture::new();
    if !fixture.contains() {
        return;
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().expect("address").port();
    let command = format!("git ls-remote http://127.0.0.1:{port}/x");
    let reached = |flags: &[&str]| {
        // Answers at once, so a client that gets through does not wait.
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            let server = scope.spawn(|| {
                let mut count = 0;
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    if listener.accept().is_ok() {
                        count += 1;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                count
            });
            fixture.run(flags, &[&command]);
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            server.join().expect("server")
        })
    };
    assert_eq!(reached(&[]), 0, "a command without the network got through");
    assert!(reached(&["--network"]) > 0, "--network did not open it");
}

#[test]
fn a_command_stopped_at_its_deadline_leaves_nothing_running() {
    let fixture = Fixture::new();
    if !fixture.contains() {
        return;
    }
    let call = json!({
        "action": "run", "command": "echo x > started.txt; sleep 600", "timeout_ms": 15_000,
    });
    let results = fixture.run_calls(&[], &[call]);
    assert!(results[0].contains("killed after 15 s"), "{}", results[0]);
    assert!(fixture.path("project/started.txt").is_file());
    // Windows keeps a folder that a process still works in.
    std::fs::remove_dir_all(fixture.path("project")).expect("nothing works in the project");
}

#[test]
fn a_container_that_fails_refuses_every_command_whatever_is_allowed() {
    let fixture = Fixture::new();
    // A file where the trial needs a folder: it fails on every Windows.
    std::fs::create_dir_all(fixture.path("home/state")).expect("state");
    fixture.write("home/state/sandbox", "in the way");
    let results = fixture.run(&["--allow-unsandboxed"], &["echo x > ran.txt"]);
    assert!(results[0].contains("was not run"), "{}", results[0]);
    assert!(!fixture.path("project/ran.txt").exists());
    let report = fixture.explain();
    assert_eq!(report["enforcement"], "refused", "{report}");
    assert_eq!(report["allow_unsandboxed"]["value"], false);
    let guidance = report["guidance"].as_str().expect("what to do");
    assert!(guidance.contains("sandbox = \"auto\""), "{guidance}");
}

#[test]
fn a_misspelt_choice_does_not_take_commands_out() {
    let fixture = Fixture::new();
    let output = fixture
        .rune()
        .env("RUNE_SANDBOX", "window")
        .args(["sandbox", "explain", "--json"])
        .output()
        .expect("explain");
    let report: Value = serde_json::from_slice(&output.stdout).expect("JSON");
    assert_ne!(report["enforcement"], "unsandboxed", "{report}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("`window` is not auto or windows"),
        "{output:?}"
    );
}

#[test]
fn nothing_changes_without_the_choice() {
    let fixture = Fixture::new();
    let mut command = fixture.rune();
    let output = command
        .env_remove("RUNE_SANDBOX")
        .args(["sandbox", "explain", "--json"])
        .output()
        .expect("explain");
    let report: Value = serde_json::from_slice(&output.stdout).expect("JSON");
    assert_eq!(report["backend"]["value"], "null");
    assert_eq!(report["enforcement"], "unsandboxed");
    assert!(report.get("not_protected").is_none(), "{report}");
    // No trial ran: it would have made its folder.
    assert!(!fixture.path("home/state/sandbox").exists());
}

#[test]
fn only_a_person_lets_a_command_out() {
    let fixture = Fixture::new();
    let call = json!({
        "action": "run", "command": "echo x > ../outside/new.txt", "outside_sandbox": true,
    });
    // Nobody can be asked in this run, and full access is no answer.
    let results = fixture.run_calls(&["--allow-unsandboxed"], &[call]);
    assert!(
        results[0].contains("running outside the sandbox was not approved"),
        "{}",
        results[0]
    );
    assert!(!fixture.path("outside/new.txt").exists());
}

#[test]
fn the_step_inside_runs_nothing_outside_the_container() {
    let fixture = Fixture::new();
    let made = fixture.path("project/made.txt");
    let cmd = Path::new(&std::env::var_os("SystemRoot").expect("SystemRoot"))
        .join("System32")
        .join("cmd.exe");
    let output = fixture
        .rune()
        .args(["__container", "inner", "--"])
        .arg(cmd)
        .args(["/C", "echo x> made.txt"])
        .output()
        .expect("inner");
    assert_eq!(output.status.code(), Some(126), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("outside the container"),
        "{output:?}"
    );
    assert!(!made.exists());
}

/// `auto` mode runs what a sandbox contains without a review. This one leaves
/// too much open for that: a project holds secrets, and so does the registry.
#[test]
fn auto_mode_does_not_count_it_as_containment() {
    let fixture = Fixture::new();
    if !fixture.contains() {
        return;
    }
    let output = fixture
        .rune()
        .args(["--permission-mode", "auto", "permissions"])
        .args(["--explain", "shell:git add a.txt", "--json"])
        .output()
        .expect("explain");
    let report: Value = serde_json::from_slice(&output.stdout).expect("JSON");
    assert_eq!(report["auto"]["settled"], "reviewed", "{report}");
}

#[test]
fn a_report_says_what_is_not_protected() {
    let fixture = Fixture::new();
    if !fixture.contains() {
        return;
    }
    let report = fixture.explain();
    assert_eq!(report["support"], "partial");
    let open = report["not_protected"].as_array().expect("list");
    assert_eq!(open.len(), rune_exec::sandbox::NOT_PROTECTED.len());
    for arguments in [["sandbox", "explain"], ["doctor", ""]] {
        let output = fixture
            .rune()
            .args(arguments.iter().filter(|argument| !argument.is_empty()))
            .output()
            .expect("report");
        let text = String::from_utf8_lossy(&output.stdout);
        for line in rune_exec::sandbox::NOT_PROTECTED {
            assert!(
                text.contains(line),
                "{arguments:?} leaves out: {line}\n{text}"
            );
        }
    }
    let output = fixture.rune().arg("status").output().expect("status");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("not the project itself"), "{text}");
}

#[test]
fn a_child_that_writes_is_held_to_its_copy_and_sees_the_projects_history() {
    let fixture = Fixture::new();
    if !fixture.contains() {
        return;
    }
    fixture.git("project", &["init", "-q", "-b", "main"]);
    fixture.write("project/one.txt", "one\n");
    fixture.git("project", &["add", "."]);
    fixture.git("project", &["commit", "-qm", "FIRST-COMMIT"]);
    let project = fixture.path("project").display().to_string();
    let project = project.replace('\\', "/");
    // The parent holds the task too, but escaped.
    let child = |turn: Turn| Turn {
        match_text: Some(":\"CHILD".to_owned()),
        ..turn
    };
    let shell = |id: &str, command: &str| {
        let run = json!({"action": "run", "command": command});
        child(Turn::call(id, "shell", &run.to_string()))
    };
    let start = json!({"action": "run", "task": "CHILD change", "write": true});
    let provider = ScriptedProvider::start(vec![
        Turn::call("start", "subagent", &start.to_string()),
        shell("log", "git log --oneline"),
        shell("made", "echo made > made.txt"),
        shell("project", &format!("echo bad > {project}/bad.txt")),
        shell("outside", "echo bad > ../../../../../../outside/bad.txt"),
        child(Turn::text("CHILD-DONE")),
        child(Turn::text("CHILD-DONE")),
        Turn::text("done"),
        Turn::text("nothing checks it"),
    ]);
    let output = fixture
        .rune()
        .env("RUNE_PROVIDER", "chat_completions")
        .env("RUNE_BASE_URL", provider.base_url())
        .env("RUNE_MODEL", "scripted")
        .env("RUNE_API_KEY_ENV", "RUNE_FIXTURE_KEY")
        .env("RUNE_FIXTURE_KEY", "fixture-key")
        .args(["--permission-mode", "full-access", "ask", "--json", "go"])
        .output()
        .expect("ask");
    assert!(output.status.success(), "{output:?}");
    let result = |id: &str| -> String {
        provider
            .requests()
            .iter()
            .map(|request| serde_json::from_str::<Value>(&request.body).expect("JSON"))
            .filter_map(|body| body["messages"].as_array().cloned())
            .flatten()
            .find(|message| message["tool_call_id"] == id)
            .and_then(|message| message["content"].as_str().map(str::to_owned))
            .unwrap_or_else(|| panic!("no result for {id}: {output:?}"))
    };
    assert!(result("log").contains("FIRST-COMMIT"), "{}", result("log"));
    assert!(succeeded(&result("made")), "{}", result("made"));
    for id in ["project", "outside"] {
        assert!(!succeeded(&result(id)), "{id}: {}", result(id));
    }
    assert!(
        result("start").contains("1 file: made.txt (new)."),
        "{}",
        result("start")
    );
    assert!(fixture.path("project/made.txt").is_file());
    assert!(!fixture.path("project/bad.txt").exists());
    assert!(!fixture.path("outside/bad.txt").exists());
}

/// What tools of every project obey is not for the commands of one to write.
#[test]
fn a_command_cannot_change_the_settings_tools_share() {
    let fixture = Fixture::new();
    if !fixture.contains() {
        return;
    }
    let cache = fixture.path("home/state/sandbox/cache");
    let shared = |name: &str| cache.join(name).display().to_string().replace('\\', "/");
    let writes: Vec<String> = [
        "npmrc",
        "cargo/config.toml",
        "cargo/config",
        "cargo/credentials.toml",
        "cargo/bin/cargo-x.exe",
    ]
    .iter()
    .map(|name| format!("echo x > '{}'", shared(name)))
    .chain([
        format!("mv '{}' '{}'", shared("cargo"), shared("other")),
        format!("mkdir '{}'", shared("cargo/bin/x")),
    ])
    .collect();
    let mut commands: Vec<&str> = writes.iter().map(String::as_str).collect();
    // Downloads are still shared.
    let kept = format!("echo x > '{}'", shared("cargo/kept.txt"));
    commands.push(&kept);
    let results = fixture.run(&[], &commands);
    let (last, refused) = results.split_last().expect("results");
    for (command, result) in commands.iter().zip(refused) {
        assert!(!succeeded(result), "{command}: {result}");
    }
    assert!(succeeded(last), "{last}");
    for name in ["npmrc", "cargo/config.toml", "cargo/config"] {
        assert!(!cache.join(name).exists(), "{name}");
    }
    assert!(cache.join("cargo/kept.txt").is_file());
}

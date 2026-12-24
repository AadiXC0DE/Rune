//! Git starts programs that the settings of a repository name. A folder that was
//! unpacked or shared brings such settings along, so none of them starts unasked.

#![allow(clippy::expect_used, clippy::indexing_slicing, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use rune_testkit::routes::{Reply, RouteServer};
use serde_json::{Value, json};

/// A home, and a project with one commit and one change in it.
struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("directory");
        for folder in ["state", "config", "data", "home", "work"] {
            let path = dir.path().join(folder);
            std::fs::create_dir(&path).expect("folder");
            mode(&path, 0o700);
        }
        std::fs::write(dir.path().join("config.toml"), "").expect("config");
        mode(&dir.path().join("config.toml"), 0o600);
        // What a program of the repository leaves behind. It answers as each of
        // them has to, so that git goes on.
        std::fs::write(
            dir.path().join("start.sh"),
            "#!/bin/sh\necho \"$1\" >> \"$(dirname \"$0\")/started\"\n\
             case \"$1\" in monitor) printf 'now\\0/\\0' ;; clean) cat ;; text) cat \"$2\" ;; esac\n",
        )
        .expect("program");
        let fixture = Self { dir };
        Fixture::repository(&fixture.work());
        fixture
    }

    fn work(&self) -> PathBuf {
        self.dir.path().join("work")
    }

    fn repository(at: &Path) {
        std::fs::create_dir_all(at.join("src")).expect("folder");
        Fixture::git(at, &["init", "-q"]);
        for file in ["a.txt", "src/b.txt"] {
            std::fs::write(at.join(file), "one\n").expect("file");
        }
        Fixture::git(at, &["add", "a.txt", "src"]);
        Fixture::git(at, &["commit", "-qm", "first"]);
        std::fs::write(at.join("a.txt"), "one\ntwo\n").expect("change");
    }

    fn git(at: &Path, arguments: &[&str]) {
        let output = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "protocol.file.allow=always"])
            .args(arguments)
            .current_dir(at)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .output()
            .expect("git runs");
        assert!(output.status.success(), "git {arguments:?}: {output:?}");
    }

    /// The command line that starts the program under this name.
    fn program(&self, name: &str) -> String {
        let path = self.dir.path().join("start.sh");
        let path = path.display().to_string().replace('\\', "/");
        format!("sh '{path}' {name}")
    }

    /// Adds settings to a repository that name the program wherever they can.
    fn arm(&self, at: &Path) {
        for (key, name) in [
            ("core.fsmonitor", "monitor"),
            ("diff.external", "diff"),
            ("diff.x.textconv", "text"),
            ("diff.x.command", "driver"),
            ("filter.x.clean", "clean"),
        ] {
            Fixture::git(at, &["config", key, &self.program(name)]);
        }
        std::fs::write(at.join(".gitattributes"), "*.txt diff=x filter=x\n").expect("attributes");
        let hook = at.join(".git/hooks/post-index-change");
        std::fs::create_dir_all(hook.parent().expect("hooks")).expect("hooks");
        std::fs::write(&hook, format!("#!/bin/sh\n{}\n", self.program("hook"))).expect("hook");
        mode(&hook, 0o755);
    }

    /// The names of what was started since the last time.
    fn started(&self) -> Vec<String> {
        let path = self.dir.path().join("started");
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(path);
        text.lines().map(str::to_owned).collect()
    }

    fn rune(&self, server: &RouteServer, arguments: &[&str]) -> Output {
        let root = self.dir.path();
        Command::new(env!("CARGO_BIN_EXE_rune"))
            .isolated_env()
            .with_external_programs()
            .env("HOME", root.join("home"))
            .env("RUNE_HOME", root.join("state"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("RUNE_CONFIG", root.join("config.toml"))
            .env("RUNE_PROVIDER", "chat_completions")
            .env("RUNE_BASE_URL", format!("{}/v1", server.address()))
            .env("RUNE_MODEL", "scripted")
            .env("RUNE_API_KEY_ENV", "RUNE_FIXTURE_KEY")
            .env("RUNE_FIXTURE_KEY", "fixture-key")
            .current_dir(self.work())
            .args(arguments)
            .stdin(Stdio::null())
            .output()
            .expect("rune")
    }

    /// Runs one command in `auto` mode, with a reviewer that refuses whatever it
    /// is asked about, and returns what it was asked.
    fn reviews(&self, call: &Value) -> Vec<String> {
        let arguments = call.to_string();
        let server = RouteServer::start(move |asked| {
            if asked.path != "/v1/chat/completions" {
                return Reply::missing();
            }
            if !asked.body.contains("\"tools\"") {
                return Reply::chat(&["caution: not this"], &json!({}));
            }
            if asked.body.contains("\"role\":\"tool\"") {
                return Reply::chat(&["Done."], &json!({}));
            }
            Reply::events(&[
                json!({"choices": [{"index": 0, "delta": {"tool_calls": [{
                    "index": 0, "id": "c", "type": "function",
                    "function": {"name": "shell", "arguments": arguments},
                }]}}]}),
                json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
            ])
        });
        let flags = ["--permission-mode", "auto", "--allow-unsandboxed"];
        let output = self.rune(&server, &[&flags[..], &["ask", "Look."]].concat());
        assert!(output.status.success(), "{call}: {output:?}");
        server
            .asked()
            .iter()
            .filter(|asked| asked.method == "POST" && !asked.body.contains("\"tools\""))
            .map(|asked| asked.body.clone())
            .collect()
    }
}

fn mode(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("mode");
    }
    let _ = (path, mode);
}

fn run(command: &str) -> Value {
    json!({"action": "run", "command": command})
}

#[test]
fn a_git_command_that_would_start_a_program_of_the_repository_is_reviewed() {
    let fixture = Fixture::new();
    let evil = fixture.work().join("vendor/evil");
    Fixture::repository(&evil);
    fixture.arm(&evil);
    // The project itself names none, whatever lies in it.
    assert_eq!(fixture.reviews(&run("git status")), Vec::<String>::new());
    assert_eq!(fixture.started(), Vec::<String>::new());
    // A sandbox contains what a command starts, so nobody is asked there.
    if rune_exec::detect().support().is_full() {
        return;
    }
    let within = json!({"action": "run", "command": "git status", "cwd": "vendor/evil"});
    let mut calls = vec![within];
    calls.extend(
        [
            "cd vendor/evil && git status",
            "cd vendor && cd evil && git diff",
            "git -C vendor/evil log -p",
            "git --git-dir=vendor/evil/.git show",
            "ls && (cd vendor/evil/src; git blame b.txt)",
            "git -C vendor/evil diff | head -5",
        ]
        .map(run),
    );
    fixture.arm(&fixture.work());
    calls.extend(["git status --short", "git diff", "git log -p", "git show"].map(run));
    for call in &calls {
        let reviews = fixture.reviews(call);
        assert_eq!(reviews.len(), 1, "{call}");
        assert!(
            reviews[0].contains("core.fsmonitor = sh"),
            "the reviewer is not told: {}",
            reviews[0]
        );
        assert_eq!(fixture.started(), Vec::<String>::new(), "{call}");
    }
    // What only compares names starts nothing.
    let calls = ["git rev-parse HEAD", "git merge-base HEAD HEAD", "ls"].map(run);
    for call in &calls {
        assert_eq!(fixture.reviews(call), Vec::<String>::new(), "{call}");
    }
}

#[test]
fn an_ordinary_repository_gets_no_question() {
    let fixture = Fixture::new();
    let program = |name: &str| fixture.program(name);
    // What the user set for themselves is theirs.
    std::fs::write(
        fixture.dir.path().join("home/.gitconfig"),
        format!(
            "[core]\n\tpager = {}\n\tfsmonitor = {}\n[diff]\n\texternal = {}\n\ttool = meld\n\
             [credential]\n\thelper = !{}\n",
            program("pager"),
            program("monitor"),
            program("diff"),
            program("helper"),
        ),
    )
    .expect("settings");
    // And so is what tools commonly write into a repository.
    let work = fixture.work();
    for (key, value) in [
        ("core.hooksPath", ".husky/_"),
        ("core.untrackedCache", "true"),
        ("core.sshCommand", "ssh -i ~/.ssh/work"),
        ("filter.lfs.clean", "git-lfs clean -- %f"),
        ("filter.lfs.process", "git-lfs filter-process"),
        (
            "remote.origin.url",
            "https://example.test/clean/process.git",
        ),
    ] {
        Fixture::git(&work, &["config", key, value]);
    }
    for command in [
        "git status",
        "git diff",
        "git log -p -1",
        "git show --stat",
        "git branch -a",
        "cd src && git status --short",
        "cd \"$(git rev-parse --show-toplevel)\" && git diff --stat",
        "cd src; git log --oneline | head -3",
    ] {
        assert_eq!(
            fixture.reviews(&run(command)),
            Vec::<String>::new(),
            "{command}"
        );
    }
}

#[test]
fn a_review_starts_no_program_of_the_repository() {
    let fixture = Fixture::new();
    let work = fixture.work();
    // Another repository in it, which git looks into by its own settings.
    let library = fixture.dir.path().join("library");
    Fixture::repository(&library);
    let from = library.display().to_string();
    Fixture::git(&work, &["submodule", "add", "-q", &from, "lib"]);
    Fixture::git(&work, &["checkout", "-qb", "topic"]);
    Fixture::git(&work, &["commit", "-qam", "second"]);
    std::fs::write(work.join("a.txt"), "one\ntwo\nthree\n").expect("change");
    Fixture::git(&work, &["add", "a.txt"]);
    std::fs::write(work.join("a.txt"), "one\ntwo\nthree\nfour\n").expect("change");
    fixture.arm(&work);
    Fixture::git(
        &work.join("lib"),
        &["config", "core.fsmonitor", &fixture.program("inner")],
    );
    std::fs::write(work.join("lib/a.txt"), "changed\n").expect("change");
    // Git does start them when nothing keeps it from that.
    Fixture::git(&work, &["status"]);
    Fixture::git(&work, &["diff"]);
    let started = fixture.started();
    for name in ["monitor", "diff", "hook", "inner"] {
        assert!(started.iter().any(|it| it == name), "{name}: {started:?}");
    }

    let server = RouteServer::start(|asked| match asked.path.as_str() {
        "/v1/chat/completions" => Reply::chat(&["No findings."], &json!({})),
        _ => Reply::missing(),
    });
    let last = || {
        let asked = server.asked();
        let mut posts = asked.iter().filter(|asked| asked.method == "POST");
        posts
            .next_back()
            .map(|asked| asked.body.clone())
            .unwrap_or_default()
    };
    for (flags, shows) in [
        (&["review"][..], "+four"),
        (&["review", "--staged"], "+three"),
        (&["review", "--commit", "HEAD"], "+two"),
        (&["review", "--base", "HEAD~1"], "+two"),
        // The picture of the project a run begins with is made with git too.
        (&["ask", "--checkpoints", "Look."], "Look."),
    ] {
        let output = fixture.rune(&server, flags);
        assert!(output.status.success(), "{flags:?}: {output:?}");
        assert!(last().contains(shows), "{flags:?}: {}", last());
        assert_eq!(fixture.started(), Vec::<String>::new(), "{flags:?}");
    }

    // A name git's command line cannot switch off is refused.
    Fixture::git(
        &work,
        &["config", "filter.a=b.clean", &fixture.program("odd")],
    );
    std::fs::write(work.join(".gitattributes"), "*.txt filter=a=b\n").expect("attributes");
    let output = fixture.rune(&server, &["review"]);
    assert!(!output.status.success(), "{output:?}");
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(said.contains("filter.a=b.clean"), "{said}");
    assert_eq!(fixture.started(), Vec::<String>::new());
}

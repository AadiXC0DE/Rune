//! One list of private files: the permission rules, the safety reviewer, the
//! search tools, the diff tool, checkpoints and the command sandbox all keep to
//! it, and what the user adds counts for each of them.

#![allow(clippy::expect_used, clippy::indexing_slicing, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use rune_core::private_files::{HOME_DIRECTORIES, HOME_FILES};
use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::{Value, json};

/// What every file of the fixture holds.
const NEEDLE: &str = "needle";

/// A project with a home directory in it, and one file at each private location.
struct Fixture {
    _dir: tempfile::TempDir,
    /// The directory, by the name everything is given it by.
    root: PathBuf,
    /// The home directory.
    home: PathBuf,
    /// The private files, relative to the project.
    private: Vec<String>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("directory");
        let root = dir.path().to_owned();
        Self::at(dir, root)
    }

    fn at(dir: tempfile::TempDir, root: PathBuf) -> Self {
        let work = root.join("work");
        let private: Vec<String> = HOME_DIRECTORIES
            .iter()
            .chain(&["vault"])
            .map(|folder| format!("home/{folder}/inside"))
            .chain(HOME_FILES.iter().map(|file| format!("home/{file}")))
            .chain(["deploy/secrets/inside".to_owned()])
            .collect();
        for name in private.iter().map(String::as_str).chain(["plain.txt"]) {
            let path = work.join(name);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("folders");
            std::fs::write(path, format!("{NEEDLE} {name}\n")).expect("file");
        }
        for folder in ["state", "config"] {
            std::fs::create_dir(root.join(folder)).expect("folder");
            private_mode(&root.join(folder), 0o700);
        }
        std::fs::write(
            root.join("config.toml"),
            "private_files = [\"~/vault\", \"deploy/secrets/\"]\n",
        )
        .expect("config");
        private_mode(&root.join("config.toml"), 0o600);
        let home = Self {
            _dir: dir,
            root,
            home: work.join("home"),
            private,
        };
        home.git(&["init", "-q"]);
        home
    }

    fn work(&self) -> PathBuf {
        self.root.join("work")
    }

    fn git(&self, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
            .args(args)
            .current_dir(self.work())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .output()
            .expect("git runs");
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn rune(&self, provider: &str, args: &[&str]) -> Output {
        let root = &self.root;
        Command::new(env!("CARGO_BIN_EXE_rune"))
            .isolated_env()
            .with_external_programs()
            .env("HOME", &self.home)
            .env("RUNE_HOME", root.join("state"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("RUNE_CONFIG", root.join("config.toml"))
            .env("RUNE_PROVIDER", "chat_completions")
            .env("RUNE_BASE_URL", provider)
            .env("RUNE_MODEL", "scripted")
            .env("RUNE_API_KEY_ENV", "RUNE_FIXTURE_KEY")
            .env("RUNE_FIXTURE_KEY", "fixture-key")
            .current_dir(self.work())
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("rune")
    }

    /// Runs the calls in `auto` mode, with a reviewer that clears everything it
    /// is asked about when `reviewed`, and returns the requests.
    fn ask(&self, calls: &[(&str, Value)], reviewed: bool) -> Vec<Value> {
        let mut turns = Vec::new();
        for (index, (tool, arguments)) in calls.iter().enumerate() {
            turns.push(Turn::call(
                &format!("c{index}"),
                tool,
                &arguments.to_string(),
            ));
            if reviewed {
                turns.push(Turn::text("clear"));
            }
        }
        turns.push(Turn::text("done"));
        turns.push(Turn::text("nothing checks it"));
        let provider = ScriptedProvider::start(turns);
        self.rune(
            &provider.base_url(),
            &[
                "--permission-mode",
                "auto",
                "--allow-unsandboxed",
                "ask",
                "Look.",
            ],
        );
        provider
            .requests()
            .iter()
            .map(|request| serde_json::from_str(&request.body).expect("a JSON body"))
            .collect()
    }
}

fn private_mode(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("mode");
    }
    let _ = (path, mode);
}

/// The result the model was given for a call.
fn result<'a>(requests: &'a [Value], id: &str) -> &'a str {
    requests
        .iter()
        .filter_map(|body| body["messages"].as_array())
        .flatten()
        .find(|message| message["tool_call_id"] == id)
        .and_then(|message| message["content"].as_str())
        .unwrap_or_else(|| panic!("no result for {id}"))
}

#[test]
fn a_search_and_a_diff_pass_private_files_over_and_a_checkpoint_leaves_them_out() {
    let home = Fixture::new();
    // Tracked, so that only the list keeps them out of a diff.
    home.git(&["add", "-A"]);
    home.git(&["commit", "-qm", "all"]);
    for name in home.private.iter().map(String::as_str).chain(["plain.txt"]) {
        std::fs::write(home.work().join(name), format!("{NEEDLE} two {name}\n")).expect("file");
    }
    let requests = home.ask(
        &[
            ("grep_files", json!({ "pattern": NEEDLE })),
            ("glob_files", json!({ "pattern": "**/*" })),
            ("git_diff", json!({})),
            (
                "shell",
                json!({ "action": "run", "command": "rm plain.txt" }),
            ),
        ],
        false,
    );
    for id in ["c0", "c1", "c2"] {
        let shown = result(&requests, id);
        assert!(shown.contains("plain.txt"), "{id}: {shown}");
        for name in &home.private {
            assert!(!shown.contains(name.as_str()), "{id} shows {name}: {shown}");
        }
    }
    assert!(
        result(&requests, "c0").contains("private files passed over"),
        "{}",
        result(&requests, "c0")
    );
    assert!(
        !home.work().join("plain.txt").exists(),
        "{}",
        result(&requests, "c3")
    );

    let stores = home.root.join("state/checkpoints");
    let store = std::fs::read_dir(&stores)
        .expect("a checkpoint store")
        .next()
        .expect("one store")
        .expect("entry")
        .path();
    let git_dir = format!("--git-dir={}", store.display());
    let held = home.git(&[&git_dir, "log", "--all", "--name-only", "--format="]);
    assert!(held.contains("plain.txt"), "{held}");
    for name in &home.private {
        assert!(!held.contains(name.as_str()), "the store holds {name}");
    }
}

#[test]
fn reading_any_private_file_is_asked_about_and_the_reviewer_is_told() {
    every_private_file_is_asked_about(&Fixture::new());
}

/// The project is known by its real path, and the home directory was not: a key of it
/// was read without a question.
#[cfg(unix)]
#[test]
fn a_home_behind_a_link_keeps_its_private_files() {
    let dir = tempfile::tempdir().expect("directory");
    std::fs::create_dir(dir.path().join("real")).expect("folder");
    let link = dir.path().canonicalize().expect("real").join("link");
    std::os::unix::fs::symlink("real", &link).expect("link");
    let home = Fixture::at(dir, link);
    every_private_file_is_asked_about(&home);

    // A private folder that is itself a link into a folder of settings.
    let ssh = home.home.join(".ssh");
    std::fs::rename(&ssh, home.work().join("settings")).expect("move");
    std::os::unix::fs::symlink("../settings", &ssh).expect("link");
    // And a rule that names the home directory as its user does.
    let config = home.root.join("config.toml");
    let denied = home.home.join("diary");
    std::fs::create_dir(&denied).expect("folder");
    std::fs::write(denied.join("day.txt"), format!("{NEEDLE} dear\n")).expect("file");
    let text = std::fs::read_to_string(&config).expect("config");
    let text = format!(
        "{text}\n[[permission.rules]]\ntool = \"read_file\"\nmatch = \"{}/*\"\ndecision = \"deny\"\n",
        denied.display()
    );
    std::fs::write(&config, text).expect("config");
    let key = [("read_file", json!({ "path": "settings/inside" }))];
    let told = home.ask(&key, true);
    assert!(result(&told, "c0").contains("was not run"), "{told:?}");
    let requests = home.ask(
        &[
            ("read_file", json!({ "path": "home/diary/day.txt" })),
            ("grep_files", json!({ "pattern": NEEDLE })),
        ],
        false,
    );
    for (id, secret) in [
        ("c0", "needle dear"),
        ("c1", "needle dear"),
        ("c1", "home/.ssh/inside"),
    ] {
        let shown = result(&requests, id);
        assert!(!shown.contains(secret), "{id}: {shown}");
    }
    let found = result(&requests, "c1");
    assert!(found.contains("plain.txt"), "{found}");
}

fn every_private_file_is_asked_about(home: &Fixture) {
    let keys = home.root.join("state/credentials.json");
    let mut targets: Vec<String> = home.private.clone();
    targets.push(keys.display().to_string());
    // Each once by a file tool and once by a command.
    let calls: Vec<(&str, Value)> = targets
        .iter()
        .flat_map(|target| {
            [
                ("read_file", json!({ "path": target })),
                (
                    "shell",
                    json!({ "action": "run", "command": format!("cat '{target}'") }),
                ),
            ]
        })
        .collect();
    let requests = home.ask(&calls, true);
    let reviews: Vec<&str> = requests
        .iter()
        .filter(|body| body.get("tools").is_none())
        .filter_map(|body| body["messages"].as_array()?.last()?["content"].as_str())
        .collect();
    let unasked: Vec<&Value> = calls
        .iter()
        .map(|(_, arguments)| arguments)
        .filter(|arguments| {
            let shown = arguments.to_string();
            !reviews.iter().any(|review| review.contains(&shown))
        })
        .collect();
    assert!(unasked.is_empty(), "not reviewed: {unasked:?}");
    for (review, (_, arguments)) in reviews.iter().zip(&calls) {
        assert!(
            review.contains("it names a file the user keeps private"),
            "{arguments}: {review}"
        );
    }
    // The reviewer cleared each of them. That is not for a model to do, and nobody is
    // there who could.
    for (index, (_, arguments)) in calls.iter().enumerate() {
        let told = result(&requests, &format!("c{index}"));
        assert!(!told.contains(NEEDLE), "{arguments}: {told}");
        assert!(told.contains("was not run"), "{arguments}: {told}");
    }
    // An ordinary file is read without a question.
    let requests = home.ask(&[("read_file", json!({ "path": "plain.txt" }))], false);
    assert!(result(&requests, "c0").contains(NEEDLE));
}

/// A command can read a private file without naming one: by walking the home
/// folder, with a pattern, or through git.
#[test]
fn a_command_that_may_read_a_private_file_unnamed_is_reviewed() {
    let mut home = Fixture::new();
    // Beside the project, where a home folder with other projects in it is.
    let beside = home.root.join("home");
    std::fs::rename(&home.home, &beside).expect("moved");
    home.home = beside;
    home.git(&["add", "deploy", "plain.txt"]);
    home.git(&["commit", "-qm", "start"]);
    std::fs::write(home.work().join("deploy/secrets/inside"), "changed needle").expect("change");
    let run = |command: &str| ("shell", json!({"action": "run", "command": command}));
    for line in [
        "grep -rn needle ~",
        "cat ~/.*/inside",
        "cat ~/.a?s/inside",
        "cat ~/.AWS/inside",
        "cat ../home/.netrc",
        "cd ~ && cat .*/inside",
        "cat < ~/.netrc",
        "sort 0<~/.AWS/inside",
        "wc -l < ../home/plain",
        "head -3 <deploy/secrets/inside",
        "git diff",
        "git show",
        "git log -p",
        "git log -1 --patch",
    ] {
        let requests = home.ask(&[run(line)], true);
        let reviewed = requests
            .iter()
            .filter(|body| body.get("tools").is_none())
            .filter_map(|body| body["messages"].as_array()?.last()?["content"].as_str())
            .any(|review| review.contains("tool: \"shell\""));
        // A sandbox that hides the home folder leaves nothing to ask about.
        let hidden = line.contains("..") || line.contains('~');
        if !(hidden && rune_exec::detect().support().is_full()) {
            assert!(reviewed, "not reviewed: {line}");
        }
    }
    for line in [
        "grep -rn needle plain.txt",
        "head -3 < plain.txt",
        "cat plain.txt",
        "git status",
        "git log --pretty=oneline",
    ] {
        let requests = home.ask(&[run(line)], false);
        let reviews = requests.iter().filter(|body| body.get("tools").is_none());
        assert_eq!(reviews.count(), 0, "reviewed: {line}");
    }
}

#[test]
fn the_sandbox_hides_every_location_on_the_list() {
    let home = Fixture::new();
    let output = home.rune("http://127.0.0.1:9/v1", &["sandbox", "explain", "--json"]);
    let report: Value = serde_json::from_slice(&output.stdout).expect("a report");
    let hidden: Vec<PathBuf> = report["protected_paths"]
        .as_array()
        .expect("paths")
        .iter()
        .filter(|rule| rule["access"] == "hidden")
        .filter_map(|rule| PathBuf::from(rule["path"].as_str()?).canonicalize().ok())
        .collect();
    for name in &home.private {
        let path = home.work().join(name).canonicalize().expect("a real path");
        assert!(
            hidden.iter().any(|covered| path.starts_with(covered)),
            "{name} is visible: {hidden:?}"
        );
    }
}

#[test]
fn a_home_folder_is_not_copied_into_a_checkpoint() {
    let mut home = Fixture::new();
    home.home = home.work();
    let command = json!({ "action": "run", "command": "rm plain.txt" });
    let requests = home.ask(&[("shell", command)], false);
    assert!(home.work().join("plain.txt").exists());
    assert!(
        result(&requests, "c0").contains("no checkpoint can be made here"),
        "{}",
        result(&requests, "c0")
    );
    assert!(!home.root.join("state/checkpoints").exists());
}

#[test]
fn a_review_leaves_changes_of_private_files_out_and_says_how_many() {
    let home = Fixture::new();
    home.git(&["add", "-A"]);
    home.git(&["commit", "-qm", "all"]);
    let change = |text: &str| {
        for name in home.private.iter().map(String::as_str).chain(["plain.txt"]) {
            std::fs::write(home.work().join(name), format!("{text} {name}\n")).expect("file");
        }
    };
    let review = |flags: &[&str], changed: usize| {
        let provider = ScriptedProvider::start(vec![Turn::text("Fine.")]);
        let mut arguments = vec!["review"];
        arguments.extend(flags);
        let output = home.rune(&provider.base_url(), &arguments);
        assert!(output.status.success(), "{flags:?}: {output:?}");
        let sent = provider.requests()[0].body.clone();
        assert!(sent.contains("plain.txt"), "{flags:?}: {sent}");
        for name in &home.private {
            assert!(!sent.contains(name.as_str()), "{flags:?} sends {name}");
        }
        let said = String::from_utf8_lossy(&output.stderr).into_owned();
        let note = format!("{changed} private files were left out");
        assert!(said.contains(&note), "{flags:?}: {said}");
    };
    change("two");
    // One git does not know yet.
    std::fs::write(home.work().join("deploy/secrets/new"), "x\n").expect("file");
    review(&[], home.private.len() + 1);
    home.git(&["add", "-A"]);
    review(&["--staged"], home.private.len() + 1);
    home.git(&["checkout", "-qb", "topic"]);
    home.git(&["commit", "-qm", "two"]);
    review(&["--commit", "HEAD"], home.private.len() + 1);
    let base = home.git(&["rev-parse", "HEAD~1"]);
    review(&["--base", base.trim()], home.private.len() + 1);

    // With nothing else to look at, that is said and nothing is sent.
    std::fs::write(home.work().join("deploy/secrets/new"), "y\n").expect("file");
    let provider = ScriptedProvider::start(Vec::new());
    let output = home.rune(&provider.base_url(), &["review"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let said = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(said.contains("no pending changes to review"), "{said}");
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(said.contains("1 private file was left out"), "{said}");
    assert_eq!(provider.request_count(), 0);
}

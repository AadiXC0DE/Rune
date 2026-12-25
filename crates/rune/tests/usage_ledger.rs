//! `rune usage` counts what every way of running a turn spends.

#![allow(clippy::expect_used, clippy::indexing_slicing, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::process::{Command, Output, Stdio};

use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::{Value, json};

/// Prices in millionths of a dollar for a million tokens, so a cost is known.
const CONFIG: &str = "session_titles = false\n\
     [models.chat_completions]\n\
     id = \"scripted\"\n\
     prices = { input = 28000000, output = 42000000 }\n";

struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("directory");
        std::fs::create_dir(dir.path().join("work")).expect("workspace");
        let config = dir.path().join("config.toml");
        std::fs::write(&config, CONFIG).expect("config");
        let state = dir.path().join("state");
        std::fs::create_dir(&state).expect("state");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            for (path, mode) in [(&config, 0o600), (&state, 0o700)] {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
                    .expect("mode");
            }
        }
        Self { dir }
    }

    fn work(&self) -> std::path::PathBuf {
        self.dir.path().join("work")
    }

    fn command(&self, provider: &str, args: &[&str]) -> Command {
        let root = self.dir.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_rune"));
        command
            .isolated_env()
            .with_external_programs()
            .env("HOME", root)
            // A benchmark copies its tasks to a temporary folder.
            .env("TEMP", root)
            .env("TMP", root)
            .env("RUNE_HOME", root.join("state"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("RUNE_CONFIG", root.join("config.toml"))
            .env("RUNE_PROVIDER", "chat_completions")
            .env("RUNE_BASE_URL", provider)
            .env("RUNE_MODEL", "scripted")
            .env("RUNE_API_KEY_ENV", "RUNE_FIXTURE_KEY")
            .env("RUNE_FIXTURE_KEY", "fixture-key")
            .env("RUNE_ALLOW_UNSANDBOXED", "1")
            .current_dir(self.work())
            .args(args);
        command
    }

    fn rune(&self, provider: &ScriptedProvider, args: &[&str]) -> Output {
        self.command(&provider.base_url(), args)
            .output()
            .expect("rune")
    }

    /// What `rune usage --json` reports.
    fn usage(&self) -> Value {
        let output = self
            .command("http://127.0.0.1:9/v1", &["usage", "--json"])
            .output()
            .expect("rune");
        serde_json::from_slice(&output.stdout).expect("a report")
    }
}

fn shell(id: &str, command: &str) -> Turn {
    let arguments = json!({ "action": "run", "command": command });
    Turn::call(id, "shell", &arguments.to_string())
}

fn report(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| panic!("{err}: {output:?}"))
}

/// A cost as written, in millionths of a dollar.
fn millionths(value: &Value) -> i64 {
    let text = value.as_str().unwrap_or_else(|| panic!("no cost: {value}"));
    let dollars: f64 = text.parse().expect("a number");
    #[allow(clippy::cast_possible_truncation)]
    let whole = (dollars * 1_000_000.0).round() as i64;
    whole
}

#[test]
fn a_run_is_counted_as_its_own_report_says() {
    let home = Home::new();
    // Only a command that adds to a file that is there is reviewed everywhere.
    std::fs::write(home.work().join("mark.dat"), "").expect("file");
    let provider = ScriptedProvider::start(vec![
        shell("reviewed", "echo x >> mark.dat"),
        Turn::text("clear"),
        Turn::call(
            "child",
            "subagent",
            r#"{"action":"run","task":"Look around."}"#,
        ),
        Turn::text("The child is done."),
        Turn::text("done"),
        Turn::text("nothing checks it"),
    ]);
    let output = home.rune(
        &provider,
        &["--permission-mode", "auto", "ask", "--json", "Go."],
    );
    let result = report(&output);
    let usage = home.usage();
    for kind in ["input_tokens", "output_tokens"] {
        assert!(result["usage"][kind].as_u64() > Some(0), "{result}");
        assert_eq!(
            usage["tokens"][kind], result["usage"][kind],
            "{kind}: {usage}"
        );
    }
    assert_eq!(
        millionths(&usage["total_cost"]),
        millionths(&result["cost_usd"]),
        "{usage}"
    );
    assert_eq!(usage["requests"], provider.request_count());
    let requests = |kind: &str| usage["by_helper"][kind]["requests"].as_u64();
    assert_eq!(requests("permission_review"), Some(1), "{usage}");
    // The child's request and the run's own.
    assert_eq!(requests("main"), Some(5), "{usage}");
}

#[test]
fn a_review_and_a_benchmark_are_counted() {
    let home = Home::new();
    let git = |args: &[&str]| {
        let done = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(home.work())
            .output()
            .expect("git");
        assert!(done.status.success(), "{done:?}");
    };
    git(&["init", "-q"]);
    std::fs::write(home.work().join("a.txt"), "a\n").expect("file");
    git(&["add", "-A"]);
    git(&["commit", "-qm", "init"]);
    std::fs::write(home.work().join("a.txt"), "b\n").expect("file");
    let provider = ScriptedProvider::start(vec![Turn::text("Looks right.")]);
    let output = home.rune(&provider, &["review", "--json"]);
    let reviewed = report(&output);
    assert_eq!(home.usage()["requests"], 1, "{reviewed}");
    assert_eq!(
        home.usage()["tokens"]["input_tokens"],
        reviewed["usage"]["input_tokens"]
    );

    let task = home.dir.path().join("tasks/one");
    std::fs::create_dir_all(task.join("repo")).expect("task");
    std::fs::write(task.join("repo/a.txt"), "a\n").expect("file");
    std::fs::write(
        task.join("task.json"),
        json!({ "prompt": "Say done.", "verify": "git --version" }).to_string(),
    )
    .expect("task");
    let provider = ScriptedProvider::start(vec![Turn::text("done")]);
    let tasks = home.dir.path().join("tasks");
    let output = home.rune(
        &provider,
        &["bench", tasks.to_str().expect("utf8"), "--json"],
    );
    assert_eq!(provider.request_count(), 1, "{output:?}");
    assert_eq!(home.usage()["requests"], 2, "{output:?}");
}

#[test]
fn a_turn_that_fails_is_counted_for_what_it_used() {
    let home = Home::new();
    let failing = || {
        ScriptedProvider::start(vec![
            shell("look", "ls"),
            Turn::http_error(400, r#"{"error":{"message":"FIXTURE_REFUSAL"}}"#),
        ])
    };
    let provider = failing();
    let output = home.rune(&provider, &["ask", "--json", "Go."]);
    assert!(!output.status.success(), "{output:?}");
    let after_ask = home.usage();
    assert_eq!(after_ask["requests"], 1, "{after_ask}");

    let provider = failing();
    let mut session = home
        .command(&provider.base_url(), &["--accessible"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("rune");
    session
        .stdin
        .take()
        .expect("input")
        .write_all(b"Go.\n/cost\n/quit\n")
        .expect("input");
    let output = session.wait_with_output().expect("output");
    let shown = String::from_utf8_lossy(&output.stdout);
    let after_session = home.usage();
    assert_eq!(after_session["requests"], 2, "{shown}");
    let input = |report: &Value| report["tokens"]["input_tokens"].as_u64();
    assert!(input(&after_session) > input(&after_ask), "{shown}");
    assert!(shown.contains("(1 turn, 1 request, "), "{shown}");
}

/// What was spent, by day, by folder and by session, and nothing of the last two in what
/// is made to be handed on.
#[test]
fn the_report_can_be_split() {
    let home = Home::new();
    let say = |folder: &str, args: &[&str]| {
        let provider = ScriptedProvider::start(vec![Turn::text("done")]);
        std::fs::create_dir_all(home.dir.path().join(folder)).expect("folder");
        let output = home
            .command(&provider.base_url(), args)
            .current_dir(home.dir.path().join(folder))
            .output()
            .expect("rune");
        assert!(output.status.success(), "{output:?}");
        output
    };
    say("work", &["ask", "Look at \u{1b}[31mthe bills."]);
    say("work", &["ask", "--continue", "Go on."]);
    say("other", &["ask", "--no-save", "Hi."]);
    let split = |by: &str| {
        let output = home
            .command("http://127.0.0.1:9/v1", &["usage", "--by", by, "--json"])
            .output()
            .expect("rune");
        let report = report(&output);
        assert_eq!(report["period"], "30d", "{report}");
        assert_eq!(report["requests"], 3, "{report}");
        report["groups"].as_array().expect("groups").clone()
    };
    let requests = |groups: &[Value]| -> Vec<u64> {
        let all = groups.iter().map(|group| group["requests"].as_u64());
        all.map(|requests| requests.expect("requests")).collect()
    };

    let folders = split("folder");
    assert_eq!(requests(&folders), [2, 1], "{folders:?}");
    let name = |at: usize| Path::new(folders[at]["name"].as_str().expect("name")).to_owned();
    assert!(name(0).ends_with("work") && name(1).ends_with("other"));
    assert!(!folders[0]["name"].to_string().contains('?'), "{folders:?}");
    assert!(millionths(&folders[0]["total_cost"]) > 0);

    let sessions = split("session");
    assert_eq!(requests(&sessions), [2, 1], "{sessions:?}");
    // A run that saves nothing has no session.
    assert_eq!(sessions[1]["name"], Value::Null);
    let id = sessions[0]["name"].as_str().expect("a session");

    // Midnight may pass while this runs.
    let days = split("day");
    assert_eq!(requests(&days).iter().sum::<u64>(), 3, "{days:?}");
    assert_eq!(days[0]["name"].as_str().map(str::len), Some(10), "{days:?}");

    let shown = |args: &[&str]| {
        let output = home.command("http://127.0.0.1:9/v1", args).output();
        let output = output.expect("rune");
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    let (_, text, _) = shown(&["usage", "--by", "session"]);
    assert!(
        text.contains(&format!("  {id} (Look at ")) && text.contains("the bills.): 2 requests, "),
        "{text}"
    );
    assert!(!text.contains('\u{1b}'), "{text:?}");
    assert!(text.contains("  not recorded: 1 requests, "), "{text}");
    let (_, exported, _) = shown(&["usage", "export"]);
    assert_eq!(exported.lines().count(), 3);
    assert!(
        !exported.contains(id) && !exported.contains("folder"),
        "{exported}"
    );
    let (worked, _, problem) = shown(&["usage", "--by", "month"]);
    assert!(
        !worked && problem.contains("day, folder or session"),
        "{problem}"
    );
}

#[test]
fn an_editor_session_is_counted() {
    let home = Home::new();
    let provider = ScriptedProvider::start(vec![shell("look", "ls"), Turn::text("done")]);
    let mut server = home
        .command(&provider.base_url(), &["--permission-mode", "auto", "acp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("editor server");
    let mut input = server.stdin.take().expect("input");
    let mut frames = BufReader::new(server.stdout.take().expect("output")).lines();
    let mut call = |id: u64, method: &str, params: Value| -> Value {
        writeln!(
            input,
            "{}",
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
        )
        .expect("write");
        loop {
            let line = frames.next().expect("a frame").expect("text");
            let frame: Value = serde_json::from_str(&line).expect("a frame");
            if frame["id"] == id {
                assert!(frame.get("error").is_none(), "{frame}");
                return frame["result"].clone();
            }
        }
    };
    call(1, "initialize", json!({"protocolVersion": 1}));
    let session = call(
        2,
        "session/new",
        json!({"cwd": Path::new(&home.work()), "mcpServers": []}),
    )["sessionId"]
        .clone();
    call(
        3,
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "Go."}]}),
    );
    // The turn is counted before it is answered.
    let usage = home.usage();
    assert_eq!(usage["requests"], 2, "{usage}");
    assert!(
        usage["tokens"]["output_tokens"].as_u64() > Some(0),
        "{usage}"
    );
    assert!(usage["total_cost"].is_string(), "{usage}");
    let split = home
        .command(
            "http://127.0.0.1:9/v1",
            &["usage", "--by", "session", "--json"],
        )
        .output()
        .expect("rune");
    assert_eq!(report(&split)["groups"][0]["name"], session);
    drop(input);
    let _ = server.wait();
}

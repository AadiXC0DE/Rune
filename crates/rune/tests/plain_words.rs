//! What people type does what they mean, and a refusal says what to do next.

#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use rune_testkit::scripted::{ScriptedProvider, Turn};
use support::terminal::Place;

struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// A command that finds no key, no settings and no terminal.
fn rune(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rune"));
    command
        .isolated_env()
        .env("HOME", dir.join("home"))
        .env("RUNE_HOME", dir.join("state"))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("RUNE_CONFIG", dir.join("user.toml"))
        .env("RUNE_RELEASES_API", support::NO_RELEASE_LOOKUP)
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::null());
    command
}

/// The same command with a provider to talk to and a key for it.
fn connected(dir: &Path, provider: &ScriptedProvider, args: &[&str]) -> Command {
    let mut command = rune(dir, args);
    command
        .env("RUNE_PROVIDER", "chat_completions")
        .env("RUNE_BASE_URL", provider.base_url())
        .env("RUNE_MODEL", "scripted")
        .env("RUNE_API_KEY_ENV", "RUNE_FIXTURE_KEY")
        .env("RUNE_FIXTURE_KEY", "fixture-key");
    command
}

fn ran(command: &mut Command) -> Ran {
    let output = command.output().expect("run rune");
    Ran {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

#[test]
fn a_mistyped_command_is_suggested_and_sends_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = ScriptedProvider::start(vec![Turn::text("this would have cost money")]);
    for (typed, expected) in [
        (&["aks", "hi"][..], "did you mean `rune ask`?"),
        (&["sesions"], "did you mean `rune sessions`?"),
        (&["model"], "did you mean `rune models`?"),
        (&["undo"], "/undo"),
        (&["fix", "the", "bug"], "rune \"fix the bug\""),
        (&["--modle", "x", "ask", "hi"], "did you mean `--model`?"),
    ] {
        let out = ran(&mut connected(dir.path(), &provider, typed));
        assert_eq!(out.code, Some(1), "{typed:?}: {}", out.stdout);
        assert!(out.stderr.contains(expected), "{typed:?}: {}", out.stderr);
    }
    let out = ran(&mut connected(dir.path(), &provider, &["help", "aks"]));
    assert!(out.stdout.contains("`rune ask`"), "{}", out.stdout);
    assert_eq!(provider.request_count(), 0);
}

#[test]
fn one_answer_is_printed_for_p_and_for_text_without_a_terminal() {
    for args in [
        &["-p", "say hi"][..],
        &["--print", "say hi"],
        &["say hi", "-p"],
        &["say hi"],
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let provider = ScriptedProvider::start(vec![Turn::text("Hi there.")]);
        let out = ran(&mut connected(dir.path(), &provider, args));
        assert_eq!(out.code, Some(0), "{args:?}: {}", out.stderr);
        assert_eq!(out.stdout, "Hi there.\n", "{args:?}");
        assert_eq!(provider.request_count(), 1, "{args:?}");
        let body = &provider.requests()[0].body;
        assert!(body.contains("say hi"), "{args:?}: {body}");
    }
}

#[test]
fn a_typed_command_shows_what_it_printed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = ScriptedProvider::start(Vec::new());
    std::fs::write(dir.path().join("user.toml"), "session_titles = false\n").expect("settings");
    let mut child = connected(
        dir.path(),
        &provider,
        &[
            "--accessible",
            "--permission-mode",
            "full-access",
            "--allow-unsandboxed",
        ],
    )
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .expect("session");
    let mut input = child.stdin.take().expect("stdin");
    writeln!(input, "!echo shown-one\n!!echo shown-two\n/exit").expect("typed");
    drop(input);
    let output = child.wait_with_output().expect("output");
    let shown = String::from_utf8_lossy(&output.stdout);
    for line in ["shown-one", "shown-two"] {
        let printed = shown.lines().any(|row| row.trim() == line);
        assert!(printed, "{line}: {shown}");
    }
    assert_eq!(provider.request_count(), 0);
}

#[test]
fn a_session_starts_with_the_prompt_of_the_command_line() {
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = ScriptedProvider::start(vec![Turn::text("First."), Turn::text("Second.")]);
    std::fs::write(dir.path().join("user.toml"), "session_titles = false\n").expect("settings");
    // A leading `!` is text here, not a command to run.
    let mut child = connected(dir.path(), &provider, &["--accessible", "!echo one two"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("session");
    let mut input = child.stdin.take().expect("stdin");
    writeln!(input, "and then\n/exit").expect("typed");
    drop(input);
    let output = child.wait_with_output().expect("output");
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{shown}");
    assert!(shown.contains("First."), "{shown}");
    assert!(shown.contains("Second."), "{shown}");
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].body.contains("!echo one two"));
    assert!(!requests[0].body.contains("and then"));
    assert!(requests[1].body.contains("and then"));
}

#[test]
fn a_flag_value_that_names_nothing_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    for (args, expected) in [
        (
            &["--provider", "antropic", "status"][..],
            &["`antropic` is not a provider", "did you mean `anthropic`?"][..],
        ),
        (
            &["status", "--theme", "nosuch"],
            &["theme nosuch", "high-contrast"],
        ),
        (
            &["--add-dir", "nosuch", "status"],
            &["`nosuch` is not a directory"],
        ),
    ] {
        let out = ran(&mut rune(dir.path(), args));
        assert_eq!(out.code, Some(1), "{args:?}: {}", out.stdout);
        for text in expected {
            assert!(out.stderr.contains(text), "{args:?}: {}", out.stderr);
        }
    }
    for args in [
        &["--provider", "kimi", "status"][..],
        &["--theme", "ember", "status"],
        &["--add-dir", ".", "status"],
    ] {
        let out = ran(&mut rune(dir.path(), args));
        assert_eq!(out.code, Some(0), "{args:?}: {}", out.stderr);
    }
}

#[test]
fn saved_directories_are_ignored_by_every_command_that_is_told_to() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(dir.path().join("extra")).expect("folder");
    std::fs::write(
        dir.path().join("user.toml"),
        "additional_directories = [\"extra\"]\n",
    )
    .expect("settings");
    let listed = |args: &[&str]| ran(&mut rune(dir.path(), args)).stdout;
    assert!(listed(&["workspace", "list"]).contains("extra"));
    let ignored = listed(&["--no-additional-dirs", "workspace", "list"]);
    assert!(!ignored.contains("extra"), "{ignored}");
}

#[test]
fn an_effort_the_model_does_not_take_is_changed_out_loud() {
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = ScriptedProvider::start(vec![Turn::text("ok"), Turn::text("ok")]);
    let ask = |effort: &str| {
        ran(connected(
            dir.path(),
            &provider,
            &[
                "--model", "gpt-5.4", "--effort", effort, "ask", "--json", "hi",
            ],
        )
        .env_remove("RUNE_MODEL"))
    };
    let out = ask("max");
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert!(
        out.stderr
            .contains("effort max is not accepted by gpt-5.4; using xhigh"),
        "{}",
        out.stderr
    );
    let result: serde_json::Value = serde_json::from_str(&out.stdout).expect("json");
    assert_eq!(result["effort"], "xhigh");
    assert!(provider.requests()[0].body.contains("\"xhigh\""));
    let out = ask("high");
    assert!(!out.stderr.contains("effort"), "{}", out.stderr);
}

#[test]
fn project_instructions_and_titles_are_left_out_when_they_are_turned_off() {
    for (on, settings) in [
        (true, ""),
        (false, "context = false\nsession_titles = false\n"),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("user.toml"), settings).expect("settings");
        std::fs::write(dir.path().join("AGENTS.md"), "Say FIXTURE-RULE often.\n").expect("rules");
        let provider = ScriptedProvider::start(vec![Turn::text("ok")]);
        let out = ran(&mut connected(dir.path(), &provider, &["ask", "name me"]));
        assert_eq!(out.code, Some(0), "{}", out.stderr);
        assert_eq!(
            provider.requests()[0].body.contains("FIXTURE-RULE"),
            on,
            "context"
        );
        let shown = ran(&mut rune(dir.path(), &["prompt", "--show"])).stdout;
        assert_eq!(shown.contains("FIXTURE-RULE"), on, "prompt --show");
        let listed = ran(&mut rune(dir.path(), &["sessions", "--json"])).stdout;
        let listed: serde_json::Value = serde_json::from_str(&listed).expect("listing");
        assert_eq!(
            listed["sessions"][0]["title"].as_str(),
            on.then_some("name me"),
            "{listed}"
        );
    }
}

/// What each problem with an account tells the person to do.
const REFUSALS: &[(u16, &str, &str, &str)] = &[
    (
        401,
        r#"{"error":{"message":"Incorrect API key provided","code":"invalid_api_key"}}"#,
        "authentication_required",
        "refused this key",
    ),
    (
        403,
        r#"{"error":{"message":"Your subscription has expired.","type":"SubscriptionError"}}"#,
        "limit_exceeded",
        "the key is fine",
    ),
    (
        402,
        r#"{"error":{"message":"Insufficient Balance"}}"#,
        "limit_exceeded",
        "add credit",
    ),
    (
        403,
        r#"{"error":{"message":"Project `proj_example` does not have access to model `scripted`","code":"model_not_found"}}"#,
        "not_found",
        "may not use this model",
    ),
];

#[test]
fn each_account_problem_names_its_own_next_step() {
    for (status, body, code, hint) in REFUSALS {
        let dir = tempfile::tempdir().expect("tempdir");
        let provider = ScriptedProvider::start(vec![Turn::http_error(*status, body)]);
        let out = ran(&mut connected(
            dir.path(),
            &provider,
            &["ask", "--json", "hi"],
        ));
        assert_eq!(out.code, Some(1), "{body}");
        let result: serde_json::Value = serde_json::from_str(&out.stdout).expect("json");
        assert_eq!(result["error_code"], *code, "{result}");
        assert!(out.stderr.contains(hint), "{body}: {}", out.stderr);
        // Only a wrong key is answered with giving another first.
        assert_eq!(
            out.stderr.contains("or correct the variable it comes from"),
            *status == 401,
            "{}",
            out.stderr
        );
        assert_eq!(provider.request_count(), 1, "{body}");
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let out = ran(&mut rune(
        dir.path(),
        &["--provider", "deepseek", "--model", "m", "ask", "hi"],
    ));
    assert_eq!(out.code, Some(1));
    assert!(out.stderr.contains("no API key found"), "{}", out.stderr);
    assert!(out.stderr.contains("DEEPSEEK_API_KEY"), "{}", out.stderr);
    assert!(
        out.stderr.contains("rune connect deepseek"),
        "{}",
        out.stderr
    );
}

/// The doctor's word on the provider: what it says and what it advises.
fn provider_check(command: &mut Command) -> (String, String) {
    let out = ran(command);
    let report: serde_json::Value = serde_json::from_str(&out.stdout).expect("report");
    let check = report["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|check| check["name"] == "provider")
        .unwrap_or_else(|| panic!("no provider check: {report}"));
    assert_eq!(check["outcome"], "fail", "{check}");
    let text = |key: &str| check[key].as_str().unwrap_or_default().to_owned();
    (text("detail"), text("hint"))
}

/// An endpoint that answers every request, a model list included, the same way.
fn refusing(status: &str, body: &str) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
    let base = format!("http://{}/v1", listener.local_addr().expect("address"));
    let reply = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    // Ends with the test process.
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let mut buffer = [0_u8; 4096];
            let _ = std::io::Read::read(&mut stream, &mut buffer);
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    base
}

#[test]
fn the_doctor_tells_a_missing_key_from_a_refused_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("user.toml"),
        "provider = \"deepseek\"\n[models]\ndeepseek = \"m\"\n",
    )
    .expect("settings");
    let (detail, hint) = provider_check(&mut rune(dir.path(), &["doctor", "--json"]));
    assert!(detail.contains("no API key found"), "{detail}");
    assert!(!detail.contains("refused"), "{detail}");
    assert!(hint.contains("DEEPSEEK_API_KEY"), "{hint}");

    for (status, body, said, advice) in [
        (
            "403 Forbidden",
            r#"{"error":{"message":"Your subscription has expired."}}"#,
            "Your subscription has expired",
            "the key is fine",
        ),
        (
            "402 Payment Required",
            r#"{"error":{"message":"Insufficient Balance"}}"#,
            "Insufficient Balance",
            "add credit",
        ),
    ] {
        let base = refusing(status, body);
        let (detail, hint) = provider_check(
            rune(dir.path(), &["doctor", "--json"])
                .env("RUNE_BASE_URL", base)
                .env("DEEPSEEK_API_KEY", "fixture-key"),
        );
        assert!(detail.contains(said), "{detail}");
        assert!(!detail.contains("not reachable"), "{detail}");
        assert!(hint.contains(advice), "{hint}");
    }
}

#[test]
fn one_saved_session_can_be_deleted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = ScriptedProvider::start(vec![Turn::text("ok"), Turn::text("ok")]);
    let mut ids = Vec::new();
    for prompt in ["keep this", "drop this"] {
        let out = ran(&mut connected(
            dir.path(),
            &provider,
            &["ask", "--json", prompt],
        ));
        let result: serde_json::Value = serde_json::from_str(&out.stdout).expect("json");
        ids.push(result["session_id"].as_str().expect("id").to_owned());
    }
    let delete = |args: &[&str]| {
        let mut all = vec!["session", "delete"];
        all.extend(args);
        ran(&mut rune(dir.path(), &all))
    };
    let listed = || ran(&mut rune(dir.path(), &["sessions"])).stdout;
    let out = delete(&[&ids[1], "--dry-run"]);
    assert!(out.stdout.contains("would remove"), "{}", out.stderr);
    assert!(listed().contains("drop this"));
    let out = delete(&[&ids[1]]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert!(out.stdout.contains("drop this"), "{}", out.stdout);
    let left = listed();
    assert!(left.contains("keep this"), "{left}");
    assert!(!left.contains("drop this"), "{left}");
    // Which one has to be said: nothing is deleted by position or by mistake.
    for args in [&[][..], &["last"], &[&ids[1]]] {
        assert_eq!(delete(args).code, Some(1), "{args:?}");
    }
    assert!(listed().contains("keep this"));
}

#[test]
fn a_run_at_a_terminal_says_what_each_call_did() {
    let turns = || {
        vec![
            Turn::call("r1", "read_file", r#"{"path":"app.py"}"#),
            Turn::call("r2", "read_file", r#"{"path":"missing.py"}"#),
            Turn::call("s1", "shell", r#"{"action":"run","command":"echo ran-it"}"#),
            Turn::text("All read."),
        ]
    };
    let told = [
        "Tool: done read_file app.py - 2 lines",
        "Tool: failed read_file missing.py - ",
        "Notice: refused shell echo ran-it: ",
    ];
    let place = Place::new(turns());
    std::fs::write(place.project().join("app.py"), "one = 1\ntwo = 2\n").expect("file");
    let asked = ["ask", "--permission-mode", "ask", "read it"];
    let mut session = place.start(&asked, 140, 40);
    let screen = session.see("All read.");
    assert_eq!(session.ended(), Some(0), "{screen}");
    for line in told {
        assert_eq!(screen.matches(line).count(), 1, "{line:?} in:\n{screen}");
    }

    // Nothing of it for a script: not in a pipe, and not beside a JSON result.
    let place = Place::new(turns());
    std::fs::write(place.project().join("app.py"), "one = 1\ntwo = 2\n").expect("file");
    let output = place.run(&asked, "");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "All read.\n");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("read_file"));
    for format in ["--json", "--jsonl"] {
        let place = Place::new(turns());
        let mut session = place.start(&[&asked[..], &[format]].concat(), 140, 60);
        assert_eq!(session.ended(), Some(0));
        let screen = session.screen();
        assert!(!screen.contains("Tool: "), "{format}:\n{screen}");
        assert!(!screen.contains("Notice: "), "{format}:\n{screen}");
    }
}

//! What a run and a session say when the provider cannot be reached or refuses
//! the key, and what a session does with a key or a command it cannot use.
#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::io::Write as _;
use std::process::{Command, Output, Stdio};

use rune_testkit::scripted::{ScriptedProvider, Turn};
use support::terminal::Place;

/// Runs the binary with `config` and `input` in folders of its own.
fn run(config: &str, args: &[&str], environment: &[(&str, &str)], input: &str) -> Output {
    let home = tempfile::tempdir().expect("home");
    let root = home.path();
    std::fs::write(root.join("config.toml"), config).expect("config");
    let mut child = Command::new(env!("CARGO_BIN_EXE_rune"))
        .isolated_env()
        .env("HOME", root)
        .env("RUNE_HOME", root.join("state"))
        .env("RUNE_CONFIG", root.join("config.toml"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .envs(environment.iter().copied())
        .current_dir(root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("rune");
    let _ = child
        .stdin
        .take()
        .expect("stdin")
        .write_all(input.as_bytes());
    child.wait_with_output().expect("output")
}

fn shown(output: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// A proxy nothing listens at, so no connection is made and no name is looked up.
fn closed_proxy() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    format!("http://{}", listener.local_addr().expect("address"))
}

const FAR_AWAY: &str = "provider = \"groq\"\nbase_url = \"https://api.example.invalid/v1\"\n\
                        model_catalog = false\n[models]\ngroq = \"m\"\n\
                        [limits]\nprovider_max_attempts = 2\n";

#[test]
fn what_cannot_be_reached_is_named_from_the_first_retry_on() {
    let proxy = closed_proxy();
    // The proxy is what does not answer, and not the host behind it.
    let place = format!(
        "the proxy {} (from HTTPS_PROXY)",
        proxy.trim_start_matches("http://")
    );
    let environment = [
        ("GROQ_API_KEY", "fixture-key"),
        ("HTTPS_PROXY", proxy.as_str()),
        ("https_proxy", proxy.as_str()),
    ];
    let output = run(FAR_AWAY, &["ask", "hello"], &environment, "");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        said.starts_with(&format!("rune: cannot reach {place}; retrying in ")),
        "{said}"
    );
    assert!(
        !said.contains("io: ") && !said.contains("os error"),
        "{said}"
    );
    let last = said.rfind(&format!("cannot reach {place}")).expect("last");
    assert!(said[last..].contains("check that the proxy runs"), "{said}");

    // What the platform said is there for whoever needs it.
    let output = run(FAR_AWAY, &["ask", "hello", "--json"], &environment, "");
    let result: serde_json::Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{output:?}"));
    assert!(result.to_string().contains("io: "), "{result}");

    let output = run(FAR_AWAY, &["--accessible"], &environment, "hello\n/quit\n");
    let said = shown(&output);
    assert!(
        said.contains(&format!("Error: cannot reach {place}")),
        "{said}"
    );
    assert!(
        !said.contains("io: ") && !said.contains("os error"),
        "{said}"
    );
}

#[test]
fn a_local_server_that_is_off_is_named_without_error_numbers() {
    let address = closed_proxy();
    let config = format!(
        "provider = \"lmstudio\"\nanonymous = true\nbase_url = \"{address}/v1\"\n[models]\nlmstudio = \"m\"\n"
    );
    let output = run(&config, &["ask", "hello"], &[], "");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    let place = address.trim_start_matches("http://");
    assert!(
        said.contains(&format!("nothing is listening at {place}")),
        "{said}"
    );
    assert!(said.contains("start the local model server"), "{said}");
    assert!(
        !said.contains("io: ") && !said.contains("os error"),
        "{said}"
    );
}

/// Everything named under a failed turn has to work where it is read.
#[test]
fn errors_inside_a_session_name_what_works_in_one() {
    for (status, body, wanted) in [
        (
            401,
            r#"{"error":{"message":"Incorrect API key provided."}}"#,
            "/connect groq takes another one",
        ),
        (
            404,
            r#"{"error":{"message":"The model `m` does not exist"}}"#,
            "/model picks another",
        ),
        (
            402,
            r#"{"error":{"message":"Insufficient Balance"}}"#,
            "/connect adds a provider",
        ),
    ] {
        let provider = ScriptedProvider::start(vec![Turn::http_error(status, body)]);
        let config = format!(
            "provider = \"groq\"\nbase_url = \"{}\"\nmodel_catalog = false\n[models]\ngroq = \"m\"\n",
            provider.base_url()
        );
        let output = run(
            &config,
            &["--accessible"],
            &[("GROQ_API_KEY", "fixture-key")],
            "hello\n/quit\n",
        );
        let said = shown(&output);
        assert!(said.contains(wanted), "{status}: {said}");
        // The start names a command for later, which is no advice about the failure.
        let (_, under) = said.split_once("Error: ").expect("the failure");
        assert!(
            !under.contains("`rune ") && !under.contains("--model"),
            "{status}: {said}"
        );
    }
}

/// The command a run names after a refusal is one that asks for another key.
#[test]
fn a_run_names_the_connection_whose_key_was_refused() {
    let refusal = r#"{"error":{"message":"Incorrect API key provided."}}"#;
    let provider = ScriptedProvider::start(vec![Turn::http_error(401, refusal)]);
    let config = format!(
        "provider = \"my-gateway\"
base_url = \"{}\"
api_key_env = \"GATEWAY_KEY\"
         [models]
my-gateway = \"m\"
",
        provider.base_url()
    );
    let output = run(
        &config,
        &["ask", "hello"],
        &[("GATEWAY_KEY", "fixture-key")],
        "",
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let said = shown(&output);
    assert!(
        said.contains("run `rune connect my-gateway` in a terminal and give another one"),
        "{said}"
    );
}

#[test]
fn an_unknown_command_names_the_one_that_was_meant() {
    let output = run(
        FAR_AWAY,
        &["--accessible"],
        &[("GROQ_API_KEY", "fixture-key")],
        "/undoo\n/clear\n/usage\n/quit\n",
    );
    let said = shown(&output);
    for wanted in [
        "unknown command `/undoo`; did you mean /undo?",
        "there is no `/clear` here; /new starts a fresh conversation",
        // `/usage` is another name of `/cost`.
        "no requests have been made in this session yet",
    ] {
        assert!(said.contains(wanted), "{wanted}: {said}");
    }
}

/// Before any work it is asked for twice more, and then it is a failure.
#[test]
fn an_answer_without_a_word_is_asked_for_again_and_then_said() {
    let place = Place::new(vec![
        Turn::text(""),
        Turn::text(""),
        Turn::text("Here it is."),
    ]);
    let output = place.run(&["ask", "what is this?"], "");
    let shown = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(shown.contains("Here it is."), "{output:?}");
    assert!(output.status.success(), "{output:?}");

    let place = Place::new((0..9).map(|_| Turn::text("")).collect());
    let mut session = place.start(&[], 100, 30);
    session.see("/ commands");
    session.submit("what is this?");
    session.see("error: the model answered nothing");
    session.see("enter retries");
    // An Enter held since the message was sent is none for this.
    std::thread::sleep(std::time::Duration::from_millis(500));
    let output = place.run(&["--accessible"], "what is this?\n");
    let shown = [&output.stdout, &output.stderr]
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .concat();
    assert!(shown.contains("the model answered nothing"), "{shown}");
    let output = place.run(&["ask", "what is this?"], "");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let shown = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        shown.contains("the model answered nothing") && shown.contains("another model"),
        "{shown}"
    );
}

/// After work the work stands, and the missing words are said.
#[test]
fn work_that_ends_without_a_word_is_said_to() {
    let work = || {
        let arguments = serde_json::json!({"action": "run", "command": "echo hi"});
        [
            Turn::call("work", "shell", &arguments.to_string()),
            Turn::text(""),
        ]
    };
    let place = Place::new(work().into_iter().chain(work()).chain(work()).collect());
    let mut session = place.start(&["--permission-mode", "full-access"], 100, 30);
    session.see("/ commands");
    session.submit("say hi");
    session
        .see("  the model answered nothing; send the message again, or /model picks another model");
    let full = ["--permission-mode", "full-access"];
    let output = place.run(&[&full[..], &["--accessible"]].concat(), "say hi\n");
    let shown = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        shown.contains("Notice: the model answered nothing; "),
        "{shown}"
    );
    let output = place.run(&[&full[..], &["ask", "say hi"]].concat(), "");
    assert!(output.status.success(), "{output:?}");
    let shown = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        shown.contains("rune: the model answered nothing; run it again"),
        "{shown}"
    );
}

#[test]
fn a_server_that_fails_is_not_said_to_have_rejected_the_request() {
    let broken = r#"{"error":{"message":"internal"}}"#;
    for (status, words) in [
        (500, "the provider has a problem of its own"),
        (400, "rejected the request"),
    ] {
        let place = Place::new(vec![Turn::http_error(status, broken)]);
        let arguments = ["ask", "--limit", "provider_max_attempts=1", "hi"];
        let output = place.run(&arguments, "");
        let shown = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(shown.contains(words), "{status}: {shown}");
        assert_eq!(
            shown.contains("rejected the request"),
            status < 500,
            "{status}: {shown}"
        );
    }
}

/// `rune doctor` gives the advice that belongs to the reason, not one for every reason.
#[test]
fn doctor_says_what_a_proxy_wants() {
    use std::io::{Read as _, Write as _};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let place = listener.local_addr().expect("address").to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            // The whole request first: closing on the rest of it would break the connection.
            let mut asked = Vec::new();
            let mut byte = [0; 1];
            while !asked.ends_with(b"\r\n\r\n") && stream.read(&mut byte).is_ok_and(|read| read > 0)
            {
                asked.push(byte[0]);
            }
            let _ = stream.write_all(
                b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n",
            );
        }
    });
    let proxy = format!("http://{place}");
    let environment = [
        ("GROQ_API_KEY", "fixture-key"),
        ("HTTPS_PROXY", proxy.as_str()),
        ("https_proxy", proxy.as_str()),
    ];
    let said = shown(&run(FAR_AWAY, &["doctor"], &environment, ""));
    assert!(said.contains("wants a name and a password"), "{said}");
    assert!(said.contains("HTTPS_PROXY=http://name:password@"), "{said}");
    assert!(!said.contains("check base_url"), "{said}");
}

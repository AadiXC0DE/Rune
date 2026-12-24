//! What a session is doing, as the terminal (OSC 7501) and Herdr are told,
//! through the real binary in a real terminal.

#![allow(clippy::expect_used, clippy::panic)]

mod support;

#[cfg(unix)]
mod pty {
    use super::support;

    fn run(scenario: &str) {
        let output = std::process::Command::new("python3")
            .args([
                "-c",
                &support::python_script(include_str!("terminal_state.py")),
                env!("CARGO_BIN_EXE_rune"),
                scenario,
            ])
            .output()
            .expect("python3 is required for the Unix state test");
        assert!(
            output.status.success(),
            "{scenario}:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn a_terminal_that_knows_the_protocol_is_told_every_state() {
        run("states");
    }

    #[test]
    fn a_wait_for_a_limit_is_told_with_its_end() {
        run("limit");
    }

    #[test]
    fn a_signal_takes_the_state_back() {
        run("signal");
    }

    #[test]
    fn a_crash_takes_the_state_back() {
        run("crash");
    }

    #[test]
    fn a_terminal_that_does_not_answer_is_told_nothing() {
        run("silent");
    }

    #[test]
    fn the_setting_turns_all_of_it_off() {
        run("off");
    }

    #[test]
    fn an_accessible_session_and_a_pipe_say_nothing() {
        run("accessible");
        run("piped");
    }

    #[test]
    fn herdr_is_told_the_state_and_how_to_resume() {
        run("herdr");
    }

    #[test]
    fn a_herdr_that_hangs_holds_nothing_up() {
        run("hanging");
    }

    #[test]
    fn doctor_says_who_is_told_and_why() {
        run("doctor");
    }
}

#[cfg(windows)]
#[path = "support/two_providers.rs"]
mod two_providers;

/// No terminal on Windows documents the protocol, so none is asked and none is
/// told. Herdr runs there too, and names itself the same way.
#[cfg(windows)]
#[test]
fn the_windows_console_is_told_nothing_and_herdr_the_state() {
    use std::time::{Duration, Instant};

    use rune_testkit::routes::{Reply, RouteServer};
    use serde_json::json;

    let provider = RouteServer::start(|asked| {
        if asked.path == "/v1/chat/completions" {
            Reply::chat(&["ANSWERED"], &json!({}))
        } else {
            Reply::missing()
        }
    });
    let home = two_providers::Home::new(&provider, &provider, "auto_upgrade = false");
    let program = home.root.path().join("herdr.cmd");
    let log = home.root.path().join("herdr.log");
    std::fs::write(&program, "@echo %*>>\"%~dp0herdr.log\"\r\n").expect("program");
    let mut command = home.command();
    command
        .env("HERDR_ENV", "1")
        .env("HERDR_PANE_ID", "w1:p2")
        .env("HERDR_SOCKET_PATH", "herdr.sock")
        .env("HERDR_BIN_PATH", &program);
    let mut console = two_providers::Keys::start_as(&command, &home);
    let calls = || std::fs::read_to_string(&log).unwrap_or_default();
    let until = |what: &str| {
        let began = Instant::now();
        while !calls().lines().last().unwrap_or_default().contains(what) {
            assert!(began.elapsed() < Duration::from_secs(30), "{}", calls());
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    until("pane report-agent w1:p2 --source rune --agent rune --state idle --seq ");
    console.submit("hello");
    console.see("ANSWERED");
    until("--state idle");
    console.submit("/quit");
    assert_eq!(console.end(), Some(0));
    until("pane release-agent w1:p2 --source rune --agent rune --seq ");
    let numbers: Vec<u64> = calls()
        .lines()
        .map(|call| {
            let (_, after) = call.split_once("--seq ").expect("a number");
            let number = after.split_whitespace().next().expect("a number");
            number.parse().expect("a number")
        })
        .collect();
    assert!(numbers.is_sorted_by(|a, b| a < b), "{numbers:?}");
    assert!(!console.sent().contains("7501"), "{}", console.sent());
}

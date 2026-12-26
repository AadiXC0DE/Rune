//! Integration tests for the command-line surface.
//!
//! These run the built binary as a subprocess, so they exercise the real
//! dispatch path including exit codes and stream separation rather than calling
//! into the library.

// Integration tests assert by panicking. The guards that forbid panicking
// apply to shipped code, where a panic on user input is a defect.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;
use support::CommandExt as _;

use std::process::Command;

/// Path of the binary under test.
fn binary() -> std::path::PathBuf {
    let mut path = std::env::current_exe().expect("test exe path");
    path.pop();
    if path.ends_with("deps") {
        path.pop();
    }
    path.join("rune")
}

/// Runs the binary with an isolated state directory.
fn run(args: &[&str]) -> Output {
    run_with_env(args, &[])
}

/// Runs the binary with an isolated state directory and extra variables.
fn run_with_env(args: &[&str], env: &[(&str, &str)]) -> Output {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let output = Command::new(binary())
        .args(args)
        .env("RUNE_RELEASES_API", support::NO_RELEASE_LOOKUP)
        .env("RUNE_HOME", dir.path().join("state"))
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("XDG_DATA_HOME", dir.path().join("data"))
        .envs(env.iter().copied())
        .output()
        .expect("run binary");

    Output {
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// Captured result of a run.
struct Output {
    status: Option<i32>,
    stdout: String,
    stderr: String,
}

#[test]
fn uninstall_never_removes_the_build_it_runs_from() {
    // A copy, so a broken guard deletes nothing the other tests run.
    let dir = tempfile::TempDir::new().expect("tempdir");
    let name = format!("rune{}", std::env::consts::EXE_SUFFIX);
    let built = dir.path().join("target").join("debug").join(&name);
    std::fs::create_dir_all(built.parent().expect("parent")).expect("dir");
    std::fs::copy(binary().with_file_name(&name), &built).expect("copy");
    // A test forking at the same moment can hold the copy's write handle
    // until its own exec, so running the copy may briefly fail as busy.
    let mut attempts = 0;
    let output = loop {
        let run = Command::new(&built)
            .args(["uninstall", "--json"])
            .env("RUNE_RELEASES_API", support::NO_RELEASE_LOOKUP)
            .env("RUNE_HOME", dir.path().join("state"))
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("XDG_DATA_HOME", dir.path().join("data"))
            .output();
        match run {
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 100 =>
            {
                attempts += 1;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            other => break other.expect("run binary"),
        }
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("development build"), "{stderr}");
    assert!(built.exists(), "the build was removed");
}

#[test]
fn version_prints_one_line_and_exits_zero() {
    let out = run(&["--version"]);
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    assert_eq!(out.stdout.lines().count(), 1, "{}", out.stdout);
    assert!(out.stdout.starts_with("rune "), "{}", out.stdout);
    assert!(out.stderr.is_empty(), "{}", out.stderr);
}

#[test]
fn ask_selects_native_gemini_from_configuration_and_environment_credentials() {
    use std::io::{BufRead as _, Read as _, Write as _};
    use std::time::{Duration, Instant};

    let frame = serde_json::json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "native answer"}]}, "finishReason": "STOP"}], "usageMetadata": {"promptTokenCount": 5, "candidatesTokenCount": 2}});
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let address = listener.local_addr().expect("address");
    let server = std::thread::spawn(move || {
        let started = Instant::now();
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(started.elapsed() < Duration::from_secs(10), "no request");
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("accept: {error}"),
            }
        };
        // `accept` inherits `O_NONBLOCK` from a nonblocking listener on macOS,
        // unlike Linux; the read timeout below is the real bound, so the
        // accepted socket must be blocking before it is read.
        stream
            .set_nonblocking(false)
            .expect("blocking request socket");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .expect("write timeout");
        let mut reader = std::io::BufReader::new(&mut stream);
        let mut line = String::new();
        reader.read_line(&mut line).expect("request line");
        assert_eq!(
            line,
            "POST /v1beta/models/gemini-fixture:streamGenerateContent?alt=sse HTTP/1.1\r\n"
        );
        let mut length = 0;
        let mut authenticated = false;
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).expect("header") > 0);
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                assert!(!name.eq_ignore_ascii_case("authorization"));
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().expect("length");
                }
                if name.eq_ignore_ascii_case("x-goog-api-key") {
                    assert_eq!(value.trim(), "fixture-key");
                    authenticated = true;
                }
            }
        }
        assert!(authenticated);
        let mut body = vec![0; length];
        reader.read_exact(&mut body).expect("body");
        drop(reader);
        let response = format!("data: {frame}\n\n");
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).expect("response");
        serde_json::from_slice::<serde_json::Value>(&body).expect("request JSON")
    });
    let dir = tempfile::tempdir().expect("isolated state");
    let output = Command::new(binary())
        .isolated_env()
        .env("HOME", dir.path())
        .env("RUNE_HOME", dir.path().join("state"))
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("XDG_DATA_HOME", dir.path().join("data"))
        .env("RUNE_PROVIDER", "google")
        .env("RUNE_BASE_URL", format!("http://{address}/v1beta"))
        .env("RUNE_MODEL", "gemini-fixture")
        .env("GEMINI_API_KEY", "fixture-key")
        .current_dir(dir.path())
        .args(["ask", "--json", "hello"])
        .output()
        .expect("ask");
    assert!(output.status.success(), "{output:?}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).expect("result");
    assert_eq!(result["output"], "native answer");
    assert_eq!(result["usage"]["input_tokens"], 5);
    assert_eq!(result["usage"]["output_tokens"], 2);
    let body = server.join().expect("native fixture");
    assert_eq!(body["contents"][0]["role"], "user");
    assert!(body.get("messages").is_none());
}

#[test]
fn version_short_flag_matches_long_flag() {
    assert_eq!(run(&["-v"]).stdout, run(&["--version"]).stdout);
    assert_eq!(run(&["version"]).stdout, run(&["--version"]).stdout);
}

#[test]
fn help_lists_every_command_group() {
    let out = run(&["--help"]);
    assert_eq!(out.status, Some(0));
    for group in [
        "Run:",
        "Sessions and local records:",
        "Account and configuration:",
        "Diagnostics and maintenance:",
    ] {
        assert!(out.stdout.contains(group), "missing group {group}");
    }
    assert!(out.stdout.contains("Global flags:"));
}

#[test]
fn help_for_one_command_shows_its_usage() {
    let out = run(&["help", "sessions"]);
    assert_eq!(out.status, Some(0));
    assert!(out.stdout.contains("rune sessions"));
    assert!(out.stdout.contains("--limit"));
}

#[test]
fn completion_prints_only_a_script_without_loading_paths_or_config() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = dir.path().join("broken.toml");
    std::fs::write(&config, "invalid toml [[").expect("write config");
    let output = Command::new(binary())
        .args(["completion", "bash"])
        .env("RUNE_HOME", "relative-path-is-invalid")
        .env("RUNE_CONFIG", config)
        .output()
        .expect("run completion");
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let script = String::from_utf8(output.stdout).expect("utf8");
    assert!(script.starts_with("# Generated by rune completion bash."));
    assert!(script.ends_with("complete -F _rune_complete rune\n"));
    assert!(script.contains("resume"));
}

#[test]
fn completion_rejects_missing_unsupported_and_extra_shell_arguments() {
    for args in [
        &["completion"][..],
        &["completion", "tcsh"][..],
        &["completion", "bash", "extra"][..],
    ] {
        let output = run(args);
        assert_eq!(output.status, Some(1), "{args:?}");
        assert!(output.stdout.is_empty(), "{}", output.stdout);
        assert!(
            output
                .stderr
                .contains("expected one supported shell: bash, zsh, fish or powershell"),
            "{}",
            output.stderr
        );
        assert!(
            output
                .stderr
                .contains("use rune completion zsh, for example")
        );
    }
    let help = run(&["completion", "--help"]);
    assert_eq!(help.status, Some(0));
    assert!(
        help.stdout
            .contains("rune completion <bash|zsh|fish|powershell>")
    );
}

#[test]
fn resume_help_and_reference_document_the_same_usage() {
    let usage = "rune resume [last|id]";
    let help = run(&["help", "resume"]);
    assert_eq!(help.status, Some(0), "{}", help.stderr);
    assert!(help.stderr.is_empty(), "{}", help.stderr);
    assert!(help.stdout.contains(usage), "{}", help.stdout);
    assert!(help.stdout.contains("latest in this workspace"));

    for args in [
        &["resume", "--help"][..],
        &["resume", "-h"][..],
        &["--help", "resume"][..],
    ] {
        let out = run(args);
        assert_eq!(out.status, Some(0), "{args:?}: {}", out.stderr);
        assert!(out.stderr.is_empty(), "{}", out.stderr);
        assert_eq!(out.stdout, help.stdout, "{args:?}");
    }

    let reference = run(&["reference"]);
    assert_eq!(reference.status, Some(0), "{}", reference.stderr);
    assert!(reference.stderr.is_empty(), "{}", reference.stderr);
    assert!(reference.stdout.contains(&format!("### `{usage}`")));
    assert!(run(&["help"]).stdout.contains("  resume "));
}

#[test]
fn reference_json_lists_every_section() {
    let out = run(&["reference", "--json"]);
    assert_eq!(out.status, Some(0), "{}", out.stderr);
    assert!(out.stderr.is_empty(), "{}", out.stderr);
    let reference: serde_json::Value = serde_json::from_str(&out.stdout).expect("JSON");
    assert_eq!(reference["version"], env!("CARGO_PKG_VERSION"));
    for section in [
        "commands",
        "global_flags",
        "settings",
        "limits",
        "keys",
        "presets",
        "doctor",
    ] {
        let entries = reference[section]
            .as_array()
            .unwrap_or_else(|| panic!("`{section}` is not a list"));
        assert!(!entries.is_empty(), "`{section}` is empty");
    }
    let commands = reference["commands"].as_array().expect("commands");
    assert!(
        commands.iter().any(|command| command["name"] == "reference"
            && command["flags"]
                .as_array()
                .is_some_and(|flags| flags.iter().any(|flag| flag["name"] == "--json"))),
        "the reference command does not list its own --json flag"
    );
    for setting in reference["settings"].as_array().expect("settings") {
        assert!(
            setting["help"]
                .as_str()
                .is_some_and(|help| !help.is_empty()),
            "{setting}"
        );
    }
    let model = reference["settings"]
        .as_array()
        .and_then(|settings| settings.iter().find(|setting| setting["key"] == "model"))
        .expect("the model setting");
    assert_eq!(model["env"], "RUNE_MODEL");
    let doctor = reference["doctor"].as_array().expect("doctor");
    assert!(doctor.iter().any(|check| check["check"] == "shell"));
}

#[test]
fn accepted_aliases_are_documented_in_help_and_reference() {
    let reference = run(&["reference"]);
    assert_eq!(reference.status, Some(0), "{}", reference.stderr);
    assert!(reference.stderr.is_empty(), "{}", reference.stderr);

    for (alias, canonical) in [
        ("login", "connect"),
        ("setup", "connect"),
        ("provider", "connect"),
        ("pr", "review"),
        ("issue", "review"),
        ("cost", "usage"),
        ("logout", "auth"),
        ("settings", "config"),
    ] {
        let help = run(&["help", alias]);
        assert_eq!(help.status, Some(0), "{alias}: {}", help.stderr);
        assert!(help.stderr.is_empty(), "{alias}: {}", help.stderr);
        assert_eq!(help.stdout, run(&["help", canonical]).stdout, "{alias}");
        assert!(help.stdout.contains(alias), "{alias}: {}", help.stdout);
        for args in [
            &[alias, "--help"][..],
            &[alias, "-h"][..],
            &["--help", alias][..],
        ] {
            let out = run(args);
            assert_eq!(out.status, Some(0), "{args:?}: {}", out.stderr);
            assert!(out.stderr.is_empty(), "{args:?}: {}", out.stderr);
            assert_eq!(out.stdout, help.stdout, "{args:?}");
        }

        let section = reference
            .stdout
            .split("### ")
            .find(|section| section.starts_with(&format!("`rune {canonical} ")))
            .expect("canonical reference entry");
        assert!(section.contains(&format!("`{alias}`")), "{section}");
        assert!(
            section.contains(&format!("Same as `rune {canonical}`")),
            "{section}"
        );
        if alias == "logout" {
            for text in [&help.stdout, section] {
                assert!(
                    text.contains("without an action, shows connection status"),
                    "{text}"
                );
                assert!(text.contains("rune auth logout"), "{text}");
            }
        }
    }
}

#[test]
fn logout_alias_shows_status_until_given_a_logout_action() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
    let paths = rune_core::paths::Paths {
        state_root: root.join("state"),
        config_root: root.join("config/rune"),
        data_root: root.join("data/rune"),
    };
    rune_net::auth::store(&paths, "anthropic", "alias-test-credential").expect("store credential");
    for args in [
        &["auth", "--json"][..],
        &["logout", "--json"][..],
        &["logout", "status", "--json"][..],
    ] {
        let out = config_mutation_command(root)
            .env("RUNE_PROVIDER", "anthropic")
            .args(args)
            .output()
            .expect("auth status");
        assert!(out.status.success(), "{args:?}: {out:?}");
        assert!(out.stderr.is_empty(), "{out:?}");
        let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid json");
        assert_eq!(value["provider"], "anthropic");
        assert!(value.get("removed").is_none(), "{value}");
        assert_eq!(
            rune_net::auth::stored_providers(&paths).expect("stored providers"),
            vec!["anthropic"]
        );
    }
    let out = config_mutation_command(root)
        .env("RUNE_PROVIDER", "anthropic")
        .args(["logout", "logout", "--json"])
        .output()
        .expect("logout action");
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid json");
    assert_eq!(value["removed"], true);
    assert!(
        rune_net::auth::stored_providers(&paths)
            .expect("stored providers")
            .is_empty()
    );
}

#[test]
fn help_for_an_unknown_command_fails_with_a_hint() {
    for args in [
        &["help", "not-real"][..],
        &["--help", "not-real"][..],
        &["-h", "not-real"][..],
    ] {
        let out = run(args);
        assert_eq!(out.status, Some(1), "{args:?}: {}", out.stdout);
        assert!(out.stdout.contains("`not-real` is not a command"));
        assert!(out.stdout.contains("run `rune help` to list the commands"));
        assert!(out.stderr.is_empty(), "{args:?}: {}", out.stderr);
    }
}

#[test]
fn top_level_help_forms_exit_zero() {
    for args in [&["help"][..], &["--help"][..], &["-h"][..]] {
        let out = run(args);
        assert_eq!(out.status, Some(0), "{args:?}: {}", out.stderr);
        assert!(out.stdout.contains("Usage:"), "{args:?}: {}", out.stdout);
        assert!(out.stderr.is_empty(), "{args:?}: {}", out.stderr);
    }
}

#[test]
fn unknown_command_fails_with_a_hint() {
    let out = run(&["frobnicate"]);
    assert_eq!(out.status, Some(1));
    assert!(out.stderr.contains("not a command"), "{}", out.stderr);
    assert!(out.stderr.contains("hint:"), "{}", out.stderr);
}

#[test]
fn unknown_global_flag_fails_before_loading_configuration() {
    let out = run(&["--nonsense"]);
    assert_eq!(out.status, Some(1));
    assert!(out.stderr.contains("--nonsense"), "{}", out.stderr);
    assert!(out.stdout.is_empty());
}

#[test]
fn unknown_effort_fails_with_the_accepted_values() {
    for args in [
        vec!["--effort", "banana", "config"],
        vec!["--effort=banana", "config"],
        vec!["config", "--effort", "banana"],
        vec!["config", "--effort=banana", "--json"],
    ] {
        let out = run(&args);
        assert_eq!(out.status, Some(1), "{args:?}: {}", out.stderr);
        assert!(out.stdout.is_empty(), "{}", out.stdout);
        for expected in [
            "invalid_field",
            "--effort",
            "banana",
            "auto, none, minimal, low, medium, high, xhigh, max",
        ] {
            assert!(out.stderr.contains(expected), "{}", out.stderr);
        }
    }
}

#[test]
fn missing_flag_value_is_reported_as_a_missing_field() {
    let out = run(&["--model"]);
    assert_eq!(out.status, Some(1));
    assert!(out.stderr.contains("requires a value"), "{}", out.stderr);
}

#[test]
fn declared_boolean_flags_with_attached_values_fail() {
    for (command, token, flag) in [
        ("sessions", "--all=no", "--all"),
        ("sessions", "--all=", "--all"),
        ("sessions", "--all=true", "--all"),
        ("sessions", "--json=false", "--json"),
        ("ask", "--no-save=no", "--no-save"),
        ("config", "--explain=no", "--explain"),
    ] {
        let out = run(&[command, token]);
        assert_eq!(out.status, Some(1), "{command} {token}: {}", out.stderr);
        assert!(out.stdout.is_empty(), "{}", out.stdout);
        assert!(out.stderr.contains("invalid_field"), "{}", out.stderr);
        assert!(
            out.stderr.contains(&format!("`{flag}` takes no value")),
            "{}",
            out.stderr
        );
    }
}

#[test]
fn session_last_inspects_the_saved_session_in_the_current_workspace() {
    use camino::Utf8PathBuf;
    use rune_core::{id::SessionId, paths::Paths};
    use rune_session::{SessionEvent, SessionStore};

    let dir = tempfile::TempDir::new().expect("tempdir");
    let root = Utf8PathBuf::from_path_buf(dir.path().canonicalize().expect("canonical tempdir"))
        .expect("utf-8 path");
    let paths = Paths {
        state_root: root.join("state"),
        config_root: root.join("config/rune"),
        data_root: root.join("data/rune"),
    };
    let workspaces = [root.join("one"), root.join("two")];
    let ids = ["sessionws001", "sessionws002"];
    for (workspace, raw) in workspaces.iter().zip(ids) {
        std::fs::create_dir(workspace).expect("workspace");
        let id: SessionId = raw.parse().expect("session id");
        let store = SessionStore::create(&paths, &id).expect("create session");
        store
            .append(SessionEvent::WorkspaceSet {
                workspace: workspace.to_string(),
            })
            .expect("save workspace");
        store
            .append(SessionEvent::UserMessage {
                text: "saved prompt".into(),
            })
            .expect("save message");
    }

    for (workspace, raw) in workspaces.iter().zip(ids) {
        let command = || {
            let mut command = Command::new(binary());
            command
                .current_dir(workspace)
                .env("RUNE_HOME", &paths.state_root)
                .env("XDG_CONFIG_HOME", root.join("config"))
                .env("XDG_DATA_HOME", root.join("data"));
            command
        };
        for selector in ["last", ids[0], ids[1]] {
            let out = command()
                .args(["session", selector, "--json"])
                .output()
                .expect("run binary");
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.stderr.is_empty());
            let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid json");
            assert_eq!(value["id"], if selector == "last" { raw } else { selector });
            assert_eq!(value["events"], 2);
        }
        let out = command()
            .args(["session", "last"])
            .output()
            .expect("run binary");
        assert!(out.status.success());
        assert!(out.stderr.is_empty());
        assert!(String::from_utf8_lossy(&out.stdout).contains(raw));
    }
}

#[test]
fn session_id_flag_inspects_the_exact_saved_session() {
    use camino::Utf8PathBuf;
    use rune_core::{id::SessionId, paths::Paths};
    use rune_session::{SessionEvent, SessionStore};

    let dir = tempfile::TempDir::new().expect("tempdir");
    let root = Utf8PathBuf::from_path_buf(dir.path().canonicalize().expect("canonical tempdir"))
        .expect("utf-8 path");
    let paths = Paths {
        state_root: root.join("state"),
        config_root: root.join("config/rune"),
        data_root: root.join("data/rune"),
    };
    let workspaces = [root.join("one"), root.join("two")];
    let ids = ["sessionws001", "sessionws002"];
    for (workspace, raw) in workspaces.iter().zip(ids) {
        std::fs::create_dir(workspace).expect("workspace");
        let id: SessionId = raw.parse().expect("session id");
        let store = SessionStore::create(&paths, &id).expect("create session");
        store
            .append(SessionEvent::WorkspaceSet {
                workspace: workspace.to_string(),
            })
            .expect("save workspace");
        store
            .append(SessionEvent::UserMessage {
                text: format!("saved prompt for {raw}"),
            })
            .expect("save message");
    }

    for args in [
        vec!["session", "--id", ids[1]],
        vec!["session", "--id=sessionws002"],
        vec!["session", "last", "--id", ids[1]],
        vec!["session", ids[0], "--id", ids[1]],
    ] {
        for json in [false, true] {
            let mut command = Command::new(binary());
            command.args(&args);
            if json {
                command.arg("--json");
            }
            let out = command
                .current_dir(&workspaces[0])
                .env("RUNE_HOME", &paths.state_root)
                .env("XDG_CONFIG_HOME", root.join("config"))
                .env("XDG_DATA_HOME", root.join("data"))
                .output()
                .expect("run binary");
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.stderr.is_empty());
            if json {
                let value: serde_json::Value =
                    serde_json::from_slice(&out.stdout).expect("valid json");
                assert_eq!(value["id"], ids[1]);
                assert_eq!(value["events"], 2);
            } else {
                let text = String::from_utf8_lossy(&out.stdout);
                assert!(text.contains(ids[1]), "{text}");
                let id: SessionId = ids[1].parse().expect("session id");
                assert!(text.contains(paths.session_dir(&id).as_str()), "{text}");
            }
        }
    }
}

#[test]
fn session_last_without_saved_sessions_reports_not_found() {
    let out = run(&["session", "last", "--json"]);
    assert_eq!(out.status, Some(1));
    assert!(out.stdout.is_empty(), "{}", out.stdout);
    assert!(out.stderr.contains("not_found"), "{}", out.stderr);
    assert!(
        out.stderr.contains("no session in this folder yet"),
        "{}",
        out.stderr
    );
}

#[test]
fn session_inspection_still_requires_a_valid_selector() {
    for (args, error) in [
        (vec!["session", "--json"], "missing_field"),
        (vec!["session", "bad", "--json"], "invalid_field"),
        (vec!["session", "--id"], "missing_field"),
        (vec!["session", "--id", "bad", "--json"], "invalid_field"),
        (vec!["session", "--id=last", "--json"], "invalid_field"),
        (vec!["session", "--id=sessionws001", "--json"], "not_found"),
        (
            vec!["session", "last", "--id=bad", "--json"],
            "invalid_field",
        ),
    ] {
        let out = run(&args);
        assert_eq!(out.status, Some(1));
        assert!(out.stdout.is_empty(), "{}", out.stdout);
        assert!(out.stderr.contains(error), "{}", out.stderr);
    }
}

#[test]
fn tree_last_reports_the_saved_branch_structure_in_the_current_workspace() {
    use camino::Utf8PathBuf;
    use rune_core::{id::SessionId, paths::Paths};
    use rune_session::{SessionEvent, SessionStore};

    let dir = tempfile::TempDir::new().expect("tempdir");
    let root = Utf8PathBuf::from_path_buf(dir.path().canonicalize().expect("canonical tempdir"))
        .expect("utf-8 path");
    let paths = Paths {
        state_root: root.join("state"),
        config_root: root.join("config/rune"),
        data_root: root.join("data/rune"),
    };
    let workspaces = [root.join("one"), root.join("two")];
    let ids = ["sessionws001", "sessionws002"];
    for ((workspace, raw), turns) in workspaces.iter().zip(ids).zip([1_u64, 2]) {
        std::fs::create_dir(workspace).expect("workspace");
        let id: SessionId = raw.parse().expect("session id");
        let store = SessionStore::create(&paths, &id).expect("create session");
        store
            .append(SessionEvent::WorkspaceSet {
                workspace: workspace.to_string(),
            })
            .expect("save workspace");
        for turn in 1..=turns {
            store
                .append(SessionEvent::UserMessage {
                    text: "saved prompt".into(),
                })
                .expect("save prompt");
            store
                .append(SessionEvent::AssistantMessage {
                    turn,
                    text: "saved reply".into(),
                })
                .expect("save reply");
        }
    }

    for (workspace, raw) in workspaces.iter().zip(ids) {
        let command = || {
            let mut command = Command::new(binary());
            command
                .current_dir(workspace)
                .env("RUNE_HOME", &paths.state_root)
                .env("XDG_CONFIG_HOME", root.join("config"))
                .env("XDG_DATA_HOME", root.join("data"));
            command
        };
        for selector in [None, Some("last"), Some(ids[0]), Some(ids[1])] {
            let out = command()
                .arg("tree")
                .args(selector)
                .arg("--json")
                .output()
                .expect("run binary");
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.stderr.is_empty());
            let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid json");
            let expected_id = match selector {
                None | Some("last") => raw,
                Some(id) => id,
            };
            let nodes = if expected_id == ids[0] { 2 } else { 4 };
            assert_eq!(
                value,
                serde_json::json!({
                    "session": expected_id,
                    "active_branch": "main",
                    "branches": [{
                        "name": "main",
                        "turns": nodes,
                        "head": nodes,
                        "diverges_at": null,
                    }],
                    "turns": nodes,
                })
            );
        }
        let out = command()
            .args(["tree", "last"])
            .output()
            .expect("run binary");
        assert!(out.status.success());
        assert!(out.stderr.is_empty());
        let text = String::from_utf8_lossy(&out.stdout);
        for expected in [raw, "main", "saved prompt", "saved reply"] {
            assert!(text.contains(expected), "{text}");
        }
    }
}

#[test]
fn tree_id_flag_reports_the_exact_saved_sessions_branch_structure() {
    use camino::Utf8PathBuf;
    use rune_core::{id::SessionId, paths::Paths};
    use rune_session::{SessionEvent, SessionStore};

    let dir = tempfile::TempDir::new().expect("tempdir");
    let root = Utf8PathBuf::from_path_buf(dir.path().canonicalize().expect("canonical tempdir"))
        .expect("utf-8 path");
    let paths = Paths {
        state_root: root.join("state"),
        config_root: root.join("config/rune"),
        data_root: root.join("data/rune"),
    };
    let workspaces = [root.join("one"), root.join("two")];
    let ids = ["sessionws001", "sessionws002"];
    for ((workspace, raw), turns) in workspaces.iter().zip(ids).zip([1_u64, 2]) {
        std::fs::create_dir(workspace).expect("workspace");
        let id: SessionId = raw.parse().expect("session id");
        let store = SessionStore::create(&paths, &id).expect("create session");
        store
            .append(SessionEvent::WorkspaceSet {
                workspace: workspace.to_string(),
            })
            .expect("save workspace");
        for turn in 1..=turns {
            store
                .append(SessionEvent::UserMessage {
                    text: format!("saved prompt for {raw}"),
                })
                .expect("save prompt");
            store
                .append(SessionEvent::AssistantMessage {
                    turn,
                    text: format!("saved reply for {raw}"),
                })
                .expect("save reply");
        }
    }

    for args in [
        vec!["tree", "--id", ids[1]],
        vec!["tree", "--id=sessionws002"],
        vec!["tree", "last", "--id", ids[1]],
        vec!["tree", ids[0], "--id", ids[1]],
    ] {
        for json in [false, true] {
            let mut command = Command::new(binary());
            command.args(&args);
            if json {
                command.arg("--json");
            }
            let out = command
                .current_dir(&workspaces[0])
                .env("RUNE_HOME", &paths.state_root)
                .env("XDG_CONFIG_HOME", root.join("config"))
                .env("XDG_DATA_HOME", root.join("data"))
                .output()
                .expect("run binary");
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.stderr.is_empty());
            if json {
                let value: serde_json::Value =
                    serde_json::from_slice(&out.stdout).expect("valid json");
                assert_eq!(
                    value,
                    serde_json::json!({
                        "session": ids[1],
                        "active_branch": "main",
                        "branches": [{
                            "name": "main",
                            "turns": 4,
                            "head": 4,
                            "diverges_at": null,
                        }],
                        "turns": 4,
                    })
                );
            } else {
                let text = String::from_utf8_lossy(&out.stdout);
                for expected in [ids[1], "main", "saved prompt", "saved reply"] {
                    assert!(text.contains(expected), "{text}");
                }
                assert!(!text.contains(ids[0]), "{text}");
            }
        }
    }
}

#[test]
fn tree_id_flag_requires_a_valid_exact_identifier() {
    for (args, error) in [
        (vec!["tree", "--id"], "missing_field"),
        (vec!["tree", "--id", "bad", "--json"], "invalid_field"),
        (vec!["tree", "--id=last", "--json"], "invalid_field"),
        (vec!["tree", "--id=sessionws001", "--json"], "not_found"),
        (vec!["tree", "last", "--id=bad", "--json"], "invalid_field"),
    ] {
        let out = run(&args);
        assert_eq!(out.status, Some(1), "{args:?}: {}", out.stderr);
        assert!(out.stdout.is_empty(), "{}", out.stdout);
        assert!(out.stderr.contains(error), "{args:?}: {}", out.stderr);
    }
}

#[test]
fn tree_last_without_saved_sessions_reports_not_found() {
    for args in [vec!["tree", "last", "--json"], vec!["tree", "--json"]] {
        let out = run(&args);
        assert_eq!(out.status, Some(1));
        assert!(out.stdout.is_empty(), "{}", out.stdout);
        assert!(out.stderr.contains("not_found"), "{}", out.stderr);
        assert!(
            out.stderr.contains("no session in this folder yet"),
            "{}",
            out.stderr
        );
    }
}

#[test]
fn tree_still_rejects_an_invalid_exact_id() {
    let out = run(&["tree", "bad", "--json"]);
    assert_eq!(out.status, Some(1));
    assert!(out.stdout.is_empty(), "{}", out.stdout);
    assert!(out.stderr.contains("invalid_field"), "{}", out.stderr);
}

#[test]
fn auth_status_json_matches_the_default_inspection() {
    let default = run(&["auth", "--json"]);
    let status = run(&["auth", "status", "--json"]);
    for out in [&default, &status] {
        assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
        assert!(out.stderr.is_empty(), "{}", out.stderr);
    }
    let default: serde_json::Value = serde_json::from_str(&default.stdout).expect("valid json");
    let status: serde_json::Value = serde_json::from_str(&status.stdout).expect("valid json");
    assert!(status.is_object());
    assert!(status["provider"].is_string());
    assert!(status["model"].is_string());
    assert!(status.get("base_url").is_some());
    assert_eq!(status, default);
}

#[test]
fn auth_status_text_matches_the_default_inspection() {
    let default = run(&["auth"]);
    let status = run(&["auth", "status"]);
    for out in [&default, &status] {
        assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
        assert!(out.stderr.is_empty(), "{}", out.stderr);
        assert!(!out.stdout.is_empty());
    }
    assert_eq!(status.stdout, default.stdout);
}

#[test]
fn usage_reports_the_selected_period_and_interval() {
    let day_ms = 24 * 60 * 60 * 1_000;
    for (args, period, days) in [
        (vec!["usage", "--json"], "24h", 1),
        (vec!["usage", "7d", "--json"], "7d", 7),
        (vec!["usage", "--period", "24h", "--json"], "24h", 1),
        (vec!["usage", "--period", "7d", "--json"], "7d", 7),
        (vec!["usage", "--period", "30d", "--json"], "30d", 30),
        (vec!["usage", "--period=7d", "--json"], "7d", 7),
        (vec!["usage", "24h", "--period", "7d", "--json"], "7d", 7),
    ] {
        let out = run(&args);
        assert_eq!(out.status, Some(0), "{args:?}: {}", out.stderr);
        let value: serde_json::Value = serde_json::from_str(&out.stdout).expect("valid json");
        assert_eq!(value["period"], period, "{args:?}");
        let now_ms = value["now_ms"].as_i64().expect("now_ms");
        let since_ms = value["since_ms"].as_i64().expect("since_ms");
        assert_eq!(now_ms - since_ms, days * day_ms, "{args:?}");
    }
}

#[test]
fn usage_rejects_an_invalid_period_flag() {
    let out = run(&["usage", "--period", "99y", "--json"]);
    assert_eq!(out.status, Some(1), "{}", out.stdout);
    assert!(out.stdout.is_empty(), "{}", out.stdout);
    assert!(out.stderr.contains("invalid_field"), "{}", out.stderr);
    assert!(out.stderr.contains("99y"), "{}", out.stderr);
    assert!(out.stderr.contains("24h, 7d, or 30d"), "{}", out.stderr);
}

#[test]
fn an_export_of_the_usage_is_not_split() {
    let output = run(&["usage", "export", "--by", "day"]);
    assert_eq!(output.status, Some(1), "{}", output.stdout);
    let said = output.stderr;
    assert!(said.contains("use `rune usage export"), "{said}");
}

#[test]
fn a_session_that_is_not_there_is_said_not_to_be() {
    let connected = [
        ("RUNE_PROVIDER", "chat_completions"),
        ("RUNE_BASE_URL", "http://127.0.0.1:1/v1"),
        ("RUNE_MODEL", "m"),
        ("OPENAI_API_KEY", "fixture-key"),
    ];
    for name in ["nosuch", "aaaaaaaaaaaa"] {
        for arguments in [&["resume", name][..], &["ask", "--resume", name, "hello"]] {
            let output = run_with_env(arguments, &connected);
            assert_ne!(output.status, Some(0), "{}", output.stdout);
            let said = output.stderr;
            assert!(said.contains(&format!("no session `{name}`")), "{said}");
            assert!(said.contains("rune sessions"), "{said}");
        }
    }
}

#[test]
fn usage_period_flag_filters_the_ledger_to_seven_days() {
    use rune_session::usage::{HelperKind, Ledger, UsageRecord, now_ms};

    let dir = tempfile::TempDir::new().expect("tempdir");
    let state = dir.path().join("state");
    let path = camino::Utf8PathBuf::from_path_buf(state.join("usage.jsonl")).expect("utf-8 path");
    let ledger = Ledger::new(path);
    let now = now_ms();
    let day_ms = 24 * 60 * 60 * 1_000;
    for (days_ago, tokens) in [(0, 11), (3, 22), (8, 44)] {
        let mut record = UsageRecord::new(now - days_ago * day_ms, "test-model", HelperKind::Main);
        record.input_tokens = Some(tokens);
        ledger.append(&record).expect("append usage");
    }

    let out = Command::new(binary())
        .args(["usage", "--period", "7d", "--json"])
        .env("RUNE_HOME", &state)
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("XDG_DATA_HOME", dir.path().join("data"))
        .output()
        .expect("run binary");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid json");
    assert_eq!(value["period"], "7d");
    assert_eq!(value["requests"], 2);
    assert_eq!(value["tokens"]["input_tokens"], 33);
}

#[test]
fn doctor_names_the_missing_provider_and_exits_one() {
    let out = run(&["doctor"]);
    assert_eq!(
        out.status,
        Some(1),
        "stdout: {}\nstderr: {}",
        out.stdout,
        out.stderr
    );
    assert!(out.stdout.contains("ok      version"), "{}", out.stdout);
    assert!(out.stdout.contains("problem provider"), "{}", out.stdout);
    assert!(
        out.stdout.contains("        fix: run rune connect"),
        "{}",
        out.stdout
    );
}

#[test]
fn doctor_json_is_parseable_and_names_every_check() {
    let out = run(&["doctor", "--json"]);
    assert_eq!(out.status, Some(1));
    let value: serde_json::Value = serde_json::from_str(&out.stdout).expect("valid json");
    let checks = value["checks"].as_array().expect("checks array");
    assert!(!checks.is_empty());
    for check in checks {
        assert!(check["name"].is_string());
        assert!(check["outcome"].is_string());
        assert!(check["detail"].is_string());
    }
    assert!(value["version"].is_string());
    assert!(value["state_root"].is_string());
}

#[test]
fn doctor_reports_an_unconfigured_provider_as_a_problem() {
    let out = run(&["doctor", "--json"]);
    let value: serde_json::Value = serde_json::from_str(&out.stdout).expect("valid json");
    let checks = value["checks"].as_array().expect("checks array");
    let provider = checks
        .iter()
        .find(|check| check["name"] == "provider")
        .expect("provider check");
    assert_eq!(provider["outcome"], "fail");
    assert!(
        provider["hint"]
            .as_str()
            .expect("hint")
            .contains("rune connect")
    );
}

#[test]
fn a_fresh_install_has_no_provider_and_says_how_to_connect_one() {
    let out = run(&["status", "--json"]);
    assert_eq!(out.status, Some(0));
    let value: serde_json::Value = serde_json::from_str(&out.stdout).expect("valid json");
    assert_eq!(value["provider"], "unconfigured");
    assert_eq!(value["provider_connected"], false);
}

#[test]
fn limits_json_lists_every_limit_with_its_source() {
    let out = run(&["limits", "--json"]);
    assert_eq!(out.status, Some(0));
    let value: serde_json::Value = serde_json::from_str(&out.stdout).expect("valid json");
    let limits = value["limits"].as_array().expect("limits array");
    assert!(
        limits.len() > 20,
        "expected the full set, got {}",
        limits.len()
    );
    for row in limits {
        assert!(row["name"].is_string());
        assert!(!row["value"].is_null() || row["value"] == "off");
        assert!(!row["default"].is_null() || row["default"] == "off");
        assert!(row["unit"].is_string());
        assert!(row["min"].is_number());
        assert!(row["description"].is_string());
    }
}

#[test]
fn limits_text_shows_defaults() {
    let out = run(&["limits"]);
    assert_eq!(out.status, Some(0));
    assert!(out.stdout.contains("max_tool_result_bytes"));
    assert!(out.stdout.contains("provider_head_timeout_ms"));
    assert!(out.stdout.contains("default"));
}

#[test]
fn a_limit_override_is_visible_in_limits_output() {
    let out = run(&["--limit", "list_entries=42", "limits", "--json"]);
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    let value: serde_json::Value = serde_json::from_str(&out.stdout).expect("valid json");
    let limits = value["limits"].as_array().expect("limits array");
    let row = limits
        .iter()
        .find(|row| row["name"] == "list_entries")
        .expect("list_entries");
    assert_eq!(row["value"], 42);
    assert_eq!(row["source"], "command_line");
}

#[test]
fn a_limit_outside_its_range_is_rejected() {
    let out = run(&["--limit", "compaction_trigger_percent=5", "limits"]);
    assert_eq!(out.status, Some(1));
    assert!(
        out.stderr.contains("compaction_trigger_percent"),
        "{}",
        out.stderr
    );
}

#[test]
fn an_unknown_limit_name_is_rejected() {
    let out = run(&["--limit", "nonsense=5", "limits"]);
    assert_eq!(out.status, Some(1));
    assert!(out.stderr.contains("not a known limit"), "{}", out.stderr);
}

#[test]
fn permissions_explain_flag_reports_one_structured_decision() {
    for args in [
        vec!["permissions", "--explain", "shell:pwd", "--json"],
        vec!["permissions", "--explain=shell:pwd", "--json"],
    ] {
        let out = run(&args);
        assert_eq!(out.status, Some(0), "{}", out.stderr);
        assert!(out.stderr.is_empty(), "{}", out.stderr);
        let value: serde_json::Value = serde_json::from_str(&out.stdout).expect("one JSON object");
        assert_eq!(value["tool"], "shell");
        assert_eq!(value["target"], "pwd");
        assert_eq!(value["mode"], "auto");
        assert_eq!(value["outcome"], "allow");
        assert_eq!(value["rule"], "shell pwd");
        assert_eq!(value["layer"], "default");
        assert!(value.get("rules").is_none(), "{value}");
    }
}

#[test]
fn permissions_explanations_preserve_positional_and_text_output() {
    let positional = run(&["permissions", "shell", "pwd"]);
    let flagged = run(&["permissions", "--explain", "shell:pwd"]);
    assert_eq!(positional.status, Some(0), "{}", positional.stderr);
    assert_eq!(flagged.status, Some(0), "{}", flagged.stderr);
    assert_eq!(flagged.stdout, positional.stdout);
    assert_eq!(
        flagged.stdout,
        "shell `pwd`: allowed (allow: matched `shell pwd` at the default layer); source: built in\n"
    );

    let json = run(&["permissions", "shell", "pwd", "--json"]);
    assert_eq!(json.status, Some(0), "{}", json.stderr);
    let value: serde_json::Value = serde_json::from_str(&json.stdout).expect("one JSON object");
    assert_eq!(value["outcome"], "allow");
    assert_eq!(value["rule"], "shell pwd");
}

#[test]
fn permissions_say_when_the_settings_file_could_not_be_read() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().canonicalize().expect("canonical root");
    let root = camino::Utf8Path::from_path(&root).expect("utf8 root");
    let path = root.join("config/rune/config.toml");
    let run = |arguments: &[&str]| {
        let output = config_mutation_command(root)
            .args(arguments)
            .output()
            .expect("rune");
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let rule = "[[permission.rules]]\ntool = \"shell\"\nmatch = \"echo *\"\ndecision = \"deny\"\n";
    rune_core::paths::write_private(&path, rule).expect("config");
    // The rules of the user, and how many others there are.
    let own = run(&["permissions"]);
    assert!(own.lines().count() < 12, "{own}");
    for part in [
        "mode: ",
        "echo *",
        " built-in rules; `rune permissions --all` lists them",
    ] {
        assert!(own.contains(part), "{own}");
    }
    let all = run(&["permissions", "--all"]);
    assert!(all.lines().count() > 100, "{all}");
    assert!(all.contains("echo *"), "{all}");

    rune_core::paths::write_private(&path, &format!("{rule}[\n")).expect("config");
    for arguments in [&["--explain", "shell:echo hi"][..], &[]] {
        let shown = run(&[&["permissions"], arguments].concat());
        let first = shown.lines().next().expect("a line");
        assert!(
            first.contains("could not be read") && first.contains("config.toml: could not parse"),
            "{shown}"
        );
    }
    let json = run(&["permissions", "--explain", "shell:echo hi", "--json"]);
    let value: serde_json::Value = serde_json::from_str(&json).expect("one JSON object");
    let unread = value["unread_settings"][0].as_str().expect("the file");
    assert!(unread.contains("config.toml: could not parse"), "{unread}");

    // A slip in the name of a setting may have been meant for the mode.
    for (text, noted) in [("permision_mode = 'ask'", true), ("theme = 'dark'", false)] {
        rune_core::paths::write_private(&path, text).expect("config");
        let shown = run(&["permissions", "--explain", "shell:echo hi"]);
        assert_eq!(shown.contains("could not be read"), noted, "{shown}");
    }
}

#[test]
fn permissions_explain_preserves_colons_in_the_target() {
    let out = run(&[
        "permissions",
        "--explain",
        "read_file:path:segment",
        "--json",
    ]);
    assert_eq!(out.status, Some(0), "{}", out.stderr);
    let value: serde_json::Value = serde_json::from_str(&out.stdout).expect("one JSON object");
    assert_eq!(value["tool"], "read_file");
    assert_eq!(value["target"], "path:segment");
    assert_eq!(value["outcome"], "allow");
    assert_eq!(value["rule"], "read_file *");
}

#[test]
fn permissions_explain_rejects_malformed_actions() {
    for action in ["pwd", ":pwd", "shell:", ""] {
        let out = run(&["permissions", "--explain", action]);
        assert_eq!(out.status, Some(1), "{action}: {}", out.stderr);
        assert!(out.stdout.is_empty(), "{}", out.stdout);
        assert!(out.stderr.contains("invalid_field"), "{}", out.stderr);
        assert!(out.stderr.contains("tool:target"), "{}", out.stderr);
        assert!(out.stderr.contains("shell:pwd"), "{}", out.stderr);
    }
}

#[test]
fn permissions_explain_reports_mode_defaults_and_effective_outcomes() {
    // The web tools are on by default: a fetch asks, and full access answers
    // that question.
    for (mode, action, outcome, rule, from_rule) in [
        ("ask", "shell:pwd", "ask", "no rule matched `pwd`", false),
        (
            "auto",
            "web_fetch:https://example.com",
            "ask",
            "web_fetch *",
            true,
        ),
        (
            "full-access",
            "web_fetch:https://example.com",
            "allow",
            "web_fetch *",
            true,
        ),
    ] {
        let out = run(&[
            "permissions",
            "--permission-mode",
            mode,
            "--explain",
            action,
            "--json",
        ]);
        assert_eq!(out.status, Some(0), "{}", out.stderr);
        let value: serde_json::Value = serde_json::from_str(&out.stdout).expect("one JSON object");
        assert_eq!(value["outcome"], outcome, "{mode}: {value}");
        assert_eq!(value["rule"], rule, "{mode}: {value}");
        assert_eq!(value["from_rule"], from_rule, "{mode}: {value}");
        assert_eq!(value["layer"], "default", "{mode}: {value}");
    }
}

#[test]
fn permissions_explain_refuses_the_web_tools_when_they_are_off() {
    let out = run_with_env(
        &[
            "permissions",
            "--explain",
            "web_search:release notes",
            "--json",
        ],
        &[("RUNE_WEB_TOOLS", "false")],
    );
    assert_eq!(out.status, Some(0), "{}", out.stderr);
    let value: serde_json::Value = serde_json::from_str(&out.stdout).expect("one JSON object");
    assert_eq!(value["outcome"], "deny", "{value}");
    assert_eq!(value["layer"], "default", "{value}");
}

#[test]
fn unknown_permission_mode_fails_with_the_accepted_values() {
    for args in [
        vec!["--permission-mode", "banana", "permissions"],
        vec!["--permission-mode=banana", "permissions"],
        vec!["permissions", "--permission-mode", "banana"],
        vec!["permissions", "--permission-mode=banana", "--json"],
        vec!["--permissions", "banana", "permissions"],
        vec!["permissions", "--permissions=banana"],
        vec![
            "--permission-mode",
            "banana",
            "--permission-mode",
            "auto",
            "permissions",
        ],
        vec!["--permission-mode=", "permissions"],
        vec!["--permission-mode", "   ", "permissions"],
    ] {
        let out = run(&args);
        assert_eq!(out.status, Some(1), "{args:?}: {}", out.stderr);
        assert!(out.stdout.is_empty(), "{}", out.stdout);
        for expected in [
            "invalid_field",
            "--permission-mode",
            "accepted modes: ask, auto, full-access",
        ] {
            assert!(out.stderr.contains(expected), "{args:?}: {}", out.stderr);
        }
    }
}

#[test]
fn accepted_permission_modes_and_aliases_still_apply() {
    for (raw, expected) in [
        ("ask", "ask"),
        ("auto", "auto"),
        ("full-access", "full_access"),
        ("full_access", "full_access"),
        ("fullaccess", "full_access"),
        ("yolo", "full_access"),
        (" ASK ", "ask"),
        (" FULL-ACCESS ", "full_access"),
    ] {
        for flag in ["--permission-mode", "--permissions"] {
            let out = run(&["permissions", flag, raw, "--json"]);
            assert_eq!(out.status, Some(0), "{flag} {raw}: {}", out.stderr);
            assert!(out.stderr.is_empty(), "{}", out.stderr);
            let value: serde_json::Value = serde_json::from_str(&out.stdout).expect("valid json");
            assert_eq!(value["mode"], expected, "{flag} {raw}: {value}");
        }
    }
}

#[test]
fn permissions_without_an_action_still_lists_rules() {
    let out = run(&["permissions", "--json"]);
    assert_eq!(out.status, Some(0), "{}", out.stderr);
    let value: serde_json::Value = serde_json::from_str(&out.stdout).expect("one JSON object");
    assert_eq!(value["mode"], "auto");
    let rules = value["rules"].as_array().expect("rules array");
    assert!(
        rules
            .iter()
            .any(|rule| rule["tool"] == "shell" && rule["pattern"] == "pwd")
    );
    assert!(value.get("outcome").is_none(), "{value}");

    let text = run(&["permissions", "--all"]);
    assert_eq!(text.status, Some(0), "{}", text.stderr);
    assert!(text.stdout.contains("mode: auto"), "{}", text.stdout);
    assert!(text.stdout.contains("pattern"), "{}", text.stdout);
}

#[test]
fn config_explain_reports_the_source_layer() {
    let out = run(&["config", "--json"]);
    assert_eq!(out.status, Some(0));
    let value: serde_json::Value = serde_json::from_str(&out.stdout).expect("valid json");
    let values = value["values"].as_array().expect("values array");
    let provider = values
        .iter()
        .find(|row| row["key"] == "provider")
        .expect("provider row");
    assert_eq!(provider["source"], "default");
    assert_eq!(value["layers"]["command_line"], "command_line");
}

#[test]
fn cli_provider_and_model_overrides_resolve_only_their_own_settings() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let config = dir.path().join("user.toml");
    std::fs::write(
        &config,
        r#"
provider = "anthropic"
base_url = "https://previous-provider.invalid"
api_key_env = "PREVIOUS_PROVIDER_KEY"
[models.anthropic]
id = "large-model"
context_window = 2000000
[models.chat_completions]
id = "chat-model"
context_window = 64000
[models.responses]
id = "large-model"
context_window = 32000
[models]
opencode = "named-model"
[providers.house-provider]
head_timeout_ms = 1000
"#,
    )
    .expect("write config");

    for (args, provider, provider_source, model, model_source, capacity, capacity_source, reset) in [
        (
            vec!["--provider", "openai", "config"],
            "openai",
            "command_line",
            "chat-model",
            "user",
            "64000",
            "user",
            true,
        ),
        (
            vec!["config", "--provider", "responses"],
            "responses",
            "command_line",
            "large-model",
            "user",
            "32000",
            "user",
            true,
        ),
        (
            vec!["--provider", "opencode", "config"],
            "opencode",
            "command_line",
            "named-model",
            "user",
            "128000",
            "default",
            true,
        ),
        (
            vec!["--provider", "house-provider", "config"],
            "house-provider",
            "command_line",
            "",
            "default",
            "128000",
            "default",
            true,
        ),
        (
            vec!["--provider", "ANTHROPIC", "config"],
            "anthropic",
            "command_line",
            "large-model",
            "user",
            "2000000",
            "user",
            false,
        ),
        (
            vec![
                "--provider",
                "openai",
                "--model",
                "explicit-model",
                "config",
            ],
            "openai",
            "command_line",
            "explicit-model",
            "command_line",
            "128000",
            "default",
            true,
        ),
        (
            vec![
                "--model",
                "explicit-model",
                "config",
                "--provider",
                "openai",
            ],
            "openai",
            "command_line",
            "explicit-model",
            "command_line",
            "128000",
            "default",
            true,
        ),
        (
            vec!["--provider", "openai", "--model", "chat-model", "config"],
            "openai",
            "command_line",
            "chat-model",
            "command_line",
            "64000",
            "user",
            true,
        ),
        (
            vec!["--model", "small-model", "config"],
            "anthropic",
            "user",
            "small-model",
            "command_line",
            "128000",
            "default",
            false,
        ),
        (
            vec!["config", "--model", "large-model"],
            "anthropic",
            "user",
            "large-model",
            "command_line",
            "2000000",
            "user",
            false,
        ),
    ] {
        let mut command = Command::new(binary());
        // Keep the fixture independent of the developer's provider environment.
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("RUNE_") {
                command.env_remove(key);
            }
        }
        let out = command
            .args(&args)
            .arg("--json")
            .current_dir(dir.path())
            .env("RUNE_CONFIG", &config)
            .env("RUNE_STATE", dir.path().join("state"))
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("XDG_DATA_HOME", dir.path().join("data"))
            .output()
            .expect("run config");
        assert!(out.status.success(), "{args:?}: {out:?}");
        assert!(out.stderr.is_empty(), "{args:?}: {out:?}");
        let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid json");
        assert_eq!(value["diagnostics"], serde_json::json!([]), "{args:?}");
        let values = value["values"].as_array().expect("values array");
        for (key, expected, source) in [
            ("provider", provider, provider_source),
            ("model", model, model_source),
            ("context_window", capacity, capacity_source),
            (
                "base_url",
                if reset {
                    "default"
                } else {
                    "https://previous-provider.invalid"
                },
                if reset { "default" } else { "user" },
            ),
            (
                "api_key_env",
                if reset {
                    "default"
                } else {
                    "PREVIOUS_PROVIDER_KEY"
                },
                if reset { "default" } else { "user" },
            ),
        ] {
            let row = values
                .iter()
                .find(|row| row["key"] == key)
                .expect("config row");
            assert_eq!(row["value"], expected, "{args:?}: {key}");
            assert_eq!(row["source"], source, "{args:?}: {key}");
        }
    }
}

#[test]
fn a_project_file_cannot_set_the_model() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    std::fs::write(dir.path().join(".rune.toml"), "model = \"sneaky\"\n").expect("write");

    let output = Command::new(binary())
        .args(["config", "--json"])
        .current_dir(dir.path())
        .env("RUNE_HOME", dir.path().join("state"))
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .output()
        .expect("run");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("valid json");
    let values = value["values"].as_array().expect("values array");
    let model = values
        .iter()
        .find(|row| row["key"] == "model")
        .expect("model row");
    assert_eq!(model["value"], "", "project file set the model");

    let diagnostics = value["diagnostics"].as_array().expect("diagnostics");
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0]["code"], "key_not_allowed_in_scope");
}

#[test]
fn a_malformed_user_config_warns_without_failing() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let config_dir = dir.path().join("config").join("rune");
    std::fs::create_dir_all(&config_dir).expect("mkdir");
    std::fs::write(config_dir.join("config.toml"), "this is not toml =").expect("write");

    let output = Command::new(binary())
        .args(["config", "--json"])
        .env("RUNE_HOME", dir.path().join("state"))
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .output()
        .expect("run");

    assert!(
        output.status.success(),
        "a warning must not fail the command"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("valid json");
    let diagnostics = value["diagnostics"].as_array().expect("diagnostics");
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0]["layer"], "user");
    assert_eq!(diagnostics[0]["code"], "invalid_configuration");
}

#[test]
fn workspace_list_is_empty_on_a_fresh_install() {
    let out = run(&["workspace", "list", "--json"]);
    assert_eq!(out.status, Some(0));
    let value: serde_json::Value = serde_json::from_str(&out.stdout).expect("valid json");
    assert_eq!(value["directories"].as_array().expect("array").len(), 0);
}

/// Isolates configuration mutations from the caller's Rune settings.
fn config_mutation_command(root: &camino::Utf8Path) -> Command {
    let mut command = Command::new(binary());
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("RUNE_") {
            command.env_remove(key);
        }
    }
    command
        .current_dir(root)
        .env("RUNE_RELEASES_API", support::NO_RELEASE_LOOKUP)
        .env("RUNE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"));
    command
}

/// A folder as the configuration names it: resolved, without the prefix Windows
/// puts before a resolved path.
fn as_written(path: &camino::Utf8Path) -> String {
    let resolved = path.canonicalize_utf8().expect("canonical directory");
    rune_core::paths::display_path(resolved.as_str())
}

#[test]
fn workspace_clear_reports_an_empty_list_and_persists_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
    let added = root.join("added");
    std::fs::create_dir(&added).expect("additional directory");
    let added = as_written(&added);

    for (args, expected) in [
        (vec!["add", added.as_str()], serde_json::json!([added])),
        (vec!["clear"], serde_json::json!([])),
        (vec!["list"], serde_json::json!([])),
        (vec!["clear"], serde_json::json!([])),
    ] {
        let out = config_mutation_command(root)
            .arg("workspace")
            .args(&args)
            .arg("--json")
            .output()
            .expect("workspace command");
        assert!(out.status.success(), "{args:?}: {out:?}");
        let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid json");
        assert_eq!(value["directories"], expected, "{args:?}");
    }
}

#[test]
fn workspace_mutations_read_and_write_the_active_config() {
    for override_path in [
        None,
        Some(""),
        Some("settings.toml"),
        Some("custom/settings.toml"),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700))
                .expect("private scratch directory");
        }
        let default_path = root.join("config/rune/config.toml");
        let default_text = "effort = 'low'\n";
        rune_core::paths::create_dir_private(default_path.parent().expect("default parent"))
            .expect("private default parent");
        rune_core::paths::write_private(&default_path, default_text).expect("default config");
        let active_path = override_path
            .filter(|path| !path.is_empty())
            .map_or_else(|| default_path.clone(), |path| root.join(path));
        let existing = root.join("existing");
        let added = root.join("added");
        std::fs::create_dir(&existing).expect("existing directory");
        std::fs::create_dir(&added).expect("added directory");
        let (existing, added) = (as_written(&existing), as_written(&added));
        let mut original: toml::Table =
            toml::from_str("effort = 'high'\n[models]\nanthropic = 'saved-model'\n")
                .expect("original config");
        original.insert(
            "additional_directories".to_owned(),
            toml::Value::Array(vec![toml::Value::String(existing.clone())]),
        );
        rune_core::paths::create_dir_private(active_path.parent().expect("active parent"))
            .expect("private active parent");
        rune_core::paths::write_private(
            &active_path,
            &toml::to_string(&original).expect("render config"),
        )
        .expect("active config");
        let mut both = vec![existing.as_str(), added.as_str()];
        both.sort_unstable();

        for (args, expected) in [
            (vec!["add", added.as_str()], both.clone()),
            (vec!["add", added.as_str()], both),
            (vec!["remove", added.as_str()], vec![existing.as_str()]),
            (vec!["clear"], vec![]),
        ] {
            let mut command = config_mutation_command(root);
            if let Some(path) = override_path {
                command.env("RUNE_CONFIG", path);
            }
            let out = command
                .arg("workspace")
                .args(&args)
                .arg("--json")
                .output()
                .expect("workspace mutation");
            assert!(out.status.success(), "{override_path:?} {args:?}: {out:?}");
            let stored: toml::Table =
                toml::from_str(&std::fs::read_to_string(&active_path).expect("read active config"))
                    .expect("parse active config");
            assert_eq!(stored["effort"], original["effort"]);
            assert_eq!(stored["models"], original["models"]);
            let directories = stored
                .get("additional_directories")
                .map_or_else(Vec::new, |value| {
                    value
                        .as_array()
                        .expect("directory array")
                        .iter()
                        .map(|value| value.as_str().expect("directory string"))
                        .collect::<Vec<_>>()
                });
            assert_eq!(directories, expected, "{override_path:?} {args:?}");
            if active_path != default_path {
                assert_eq!(
                    std::fs::read_to_string(&default_path).expect("default"),
                    default_text
                );
            }
            // Reload in a fresh process, including after clear.
            let mut command = config_mutation_command(root);
            if let Some(path) = override_path {
                command.env("RUNE_CONFIG", path);
            }
            let out = command
                .args(["workspace", "list", "--json"])
                .output()
                .expect("list");
            assert!(out.status.success(), "{out:?}");
            let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
            assert_eq!(value["directories"], serde_json::json!(expected));
        }
    }
}

#[test]
fn a_workspace_directory_is_added_beside_the_comments() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
    let path = root.join("custom/config.toml");
    let canonical = |name: &str| {
        std::fs::create_dir(root.join(name)).expect("directory");
        root.join(name).canonicalize_utf8().expect("canonical")
    };
    let (zeta, alpha) = (canonical("zeta"), canonical("alpha"));
    let before = format!(
        "# shared code\nadditional_directories = [\n    '{zeta}', # the library\n]\ntheme = 'dark' # late nights\n"
    );
    private_file(&path, &before);
    let run = |args: &[&str]| {
        let out = config_mutation_command(root)
            .arg("workspace")
            .args(args)
            .env("RUNE_CONFIG", &path)
            .output()
            .expect("workspace");
        assert!(out.status.success(), "{out:?}");
        std::fs::read_to_string(&path).expect("config")
    };
    // Written as a person would write it, without the prefix of a resolved path.
    let literal = toml::Value::String(rune_core::paths::display_path(alpha.as_str()));
    assert_eq!(
        run(&["add", "alpha"]),
        before.replace(
            &format!("    '{zeta}'"),
            &format!("    {literal},\n    '{zeta}'")
        )
    );
    assert_eq!(run(&["remove", alpha.as_str()]), before);
}

#[test]
fn config_mutations_create_an_override_without_creating_the_default() {
    for (args, override_path) in [
        (
            vec!["workspace", "add", ".", "--json"],
            "custom/settings.toml",
        ),
        (
            vec![
                "--offline",
                "connect",
                "anthropic",
                "--model",
                "saved-model",
                "--json",
            ],
            "custom/settings.toml",
        ),
        (vec!["workspace", "add", ".", "--json"], "settings.toml"),
        (
            vec![
                "--offline",
                "connect",
                "anthropic",
                "--model",
                "saved-model",
                "--json",
            ],
            "settings.toml",
        ),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
        let path = root.join(override_path);
        let out = config_mutation_command(root)
            .args(&args)
            .env("RUNE_CONFIG", override_path)
            .env("ANTHROPIC_API_KEY", "test-key")
            .output()
            .expect("config mutation");
        assert!(out.status.success(), "{args:?}: {out:?}");
        let text = rune_core::paths::read_private(&path, 4096)
            .expect("private config")
            .expect("created config");
        let stored: toml::Table = toml::from_str(&text).expect("parse config");
        if args[0] == "workspace" {
            assert_eq!(
                stored["additional_directories"]
                    .as_array()
                    .expect("array")
                    .len(),
                1
            );
        } else {
            assert_eq!(stored["provider"].as_str(), Some("anthropic"));
            assert_eq!(stored["models"]["anthropic"].as_str(), Some("saved-model"));
        }
        assert!(
            !root.join("config").exists(),
            "default config directory was created"
        );
    }
}

#[test]
fn provider_selection_preserves_the_override_and_leaves_the_default_unchanged() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
    let default_path = root.join("config/rune/config.toml");
    let default_text = "effort = 'low'\n";
    rune_core::paths::create_dir_private(default_path.parent().expect("default parent"))
        .expect("private default parent");
    rune_core::paths::write_private(&default_path, default_text).expect("default config");
    let path = root.join("custom/settings.toml");
    rune_core::paths::create_dir_private(path.parent().expect("active parent"))
        .expect("private active parent");
    rune_core::paths::write_private(
        &path,
        "effort = 'high'\n[models]\nresponses = 'other-model'\n",
    )
    .expect("active config");
    let out = config_mutation_command(root)
        .args([
            "--offline",
            "connect",
            "anthropic",
            "--model",
            "saved-model",
            "--json",
        ])
        .env("RUNE_CONFIG", &path)
        .env("ANTHROPIC_API_KEY", "test-key")
        .output()
        .expect("connect");
    assert!(out.status.success(), "{out:?}");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("report");
    assert_eq!(report["model"], "saved-model");
    assert!(report.get("next_step").is_none());
    let stored: toml::Table =
        toml::from_str(&std::fs::read_to_string(&path).expect("active config"))
            .expect("parse config");
    assert_eq!(stored["provider"].as_str(), Some("anthropic"));
    assert_eq!(
        stored["base_url"].as_str(),
        Some("https://api.anthropic.com")
    );
    assert_eq!(stored["models"]["anthropic"].as_str(), Some("saved-model"));
    assert_eq!(stored["models"]["responses"].as_str(), Some("other-model"));
    assert_eq!(stored["effort"].as_str(), Some("high"));
    assert_eq!(
        std::fs::read_to_string(&default_path).expect("default config"),
        default_text
    );
}

#[test]
fn an_unknown_workspace_subcommand_is_rejected() {
    let out = run(&["workspace", "frobnicate"]);
    assert_eq!(out.status, Some(1));
    assert!(
        out.stderr.contains("list, add, remove, or clear"),
        "{}",
        out.stderr
    );
}

#[test]
fn prompt_show_has_no_run_context() {
    // The headless note goes in `ask`'s user turn, never the system prompt.
    let out = run(&["--offline", "prompt", "--show"]);
    assert_eq!(out.status, Some(0), "{}", out.stderr);
    assert!(!out.stdout.is_empty());
    assert!(!out.stdout.contains("run_context"), "{}", out.stdout);
}

#[test]
fn prompt_reports_the_built_in_source() {
    let out = run(&["prompt"]);
    assert_eq!(out.status, Some(0));
    assert!(out.stdout.contains("built in"), "{}", out.stdout);
}

#[test]
fn prompt_tools_prints_each_advertised_schema_and_its_measured_size() {
    let tools = run(&["prompt", "--tools"]);
    assert_eq!(tools.status, Some(0), "stderr: {}", tools.stderr);
    let lines: Vec<&str> = tools.stdout.lines().collect();
    assert!(!lines.is_empty(), "no tools printed");
    for line in &lines {
        let value: serde_json::Value = serde_json::from_str(line).expect("one JSON object a line");
        assert!(value["name"].is_string(), "{line}");
        assert!(value["input_schema"].is_object(), "{line}");
    }

    // The reported size is the bytes of exactly those lines, so the gate and a
    // reader measure the same thing.
    let summary = run(&["prompt", "--json"]);
    let value: serde_json::Value = serde_json::from_str(&summary.stdout).expect("json");
    let bytes: usize = lines.iter().map(|line| line.len()).sum();
    assert_eq!(value["tools"], lines.len());
    assert_eq!(value["tool_bytes"], bytes);
}

#[test]
fn an_unavailable_surface_says_so_explicitly() {
    // Fetching a release over the network is genuinely unsupported: the
    // installer only takes an artifact the caller supplies.
    let out = run(&[
        "upgrade",
        "--from",
        "https://example.test/rune",
        "--checksum",
        "00",
    ]);
    assert_eq!(out.status, Some(1));
    assert!(
        out.stderr.contains("not available in this build"),
        "{}",
        out.stderr
    );
}

#[test]
fn stdout_stays_clean_of_diagnostics() {
    // Machine consumers read stdout, so an error must not write there.
    let out = run(&["frobnicate"]);
    assert!(
        out.stdout.is_empty(),
        "stdout was not empty: {}",
        out.stdout
    );
    assert!(!out.stderr.is_empty());
}

#[test]
fn benchmark_short_circuits_before_configuration() {
    // With the benchmark variable set the process must exit after dispatch, so
    // a broken configuration cannot make the startup measurement fail.
    let dir = tempfile::TempDir::new().expect("tempdir");
    let config_dir = dir.path().join("config").join("rune");
    std::fs::create_dir_all(&config_dir).expect("mkdir");
    std::fs::write(config_dir.join("config.toml"), "broken =").expect("write");

    let output = Command::new(binary())
        .args(["doctor"])
        .env("RUNE_RELEASES_API", support::NO_RELEASE_LOOKUP)
        .env("RUNE_HOME", dir.path().join("state"))
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("RUNE_BENCH", "1")
        .output()
        .expect("run");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
}

#[test]
fn benchmark_does_not_suppress_help_or_version() {
    // Help and version must still answer when the benchmark variable is set,
    // otherwise a startup measurement could not cover those paths.
    for args in [vec!["--help"], vec!["--version"]] {
        let output = Command::new(binary())
            .args(&args)
            .env("RUNE_BENCH", "1")
            .output()
            .expect("run");
        assert!(output.status.success(), "{args:?}");
        assert!(!output.stdout.is_empty(), "{args:?} printed nothing");
    }
}

/// A listener that counts the connections it accepts and answers none.
struct Listener {
    port: u16,
    accepts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Listener {
    fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let accepts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&accepts);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stream.is_err() {
                    break;
                }
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        Self { port, accepts }
    }

    fn count(&self) -> usize {
        self.accepts.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// A remote endpoint, which offline mode refuses before resolving its name.
const REMOTE_BASE_URL: (&str, &str) = ("RUNE_BASE_URL", "https://provider.example.invalid/v1");

/// Runs the binary against a provider served at the listener's port.
fn run_against(
    listener: &Listener,
    model: Option<&str>,
    extra: &[(&str, &str)],
    args: &[&str],
) -> Output {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let mut command = Command::new(binary());
    command
        .args(args)
        .env("RUNE_HOME", dir.path().join("state"))
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("XDG_DATA_HOME", dir.path().join("data"))
        .env("RUNE_PROVIDER", "chat_completions")
        .env(
            "RUNE_BASE_URL",
            format!("http://127.0.0.1:{}/v1", listener.port),
        )
        .env("RUNE_API_KEY_ENV", "RUNE_CLI_TEST_KEY")
        .env("RUNE_CLI_TEST_KEY", "sk-test")
        .env_remove("RUNE_MODEL")
        .env_remove("RUNE_OFFLINE");
    if let Some(model) = model {
        command.env("RUNE_MODEL", model);
    }
    for (key, value) in extra {
        command.env(key, value);
    }
    let output = command.output().expect("run binary");
    Output {
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

#[test]
fn offline_after_the_command_refuses_the_request() {
    // Offline after the command refuses the request just as it does before it.
    // A loopback server is still reached offline, so the endpoint is remote.
    let listener = Listener::start();
    for args in [
        vec!["ask", "--offline", "hi"],
        vec!["ask", "hi", "--offline"],
    ] {
        let out = run_against(&listener, Some("m"), &[REMOTE_BASE_URL], &args);
        assert_eq!(out.status, Some(1), "{args:?}: {}", out.stderr);
        assert!(out.stderr.contains("disabled"), "{args:?}: {}", out.stderr);
    }
    assert_eq!(listener.count(), 0, "an offline run reached the endpoint");
}

#[test]
fn offline_in_the_user_file_preserves_the_model_and_refuses_requests() {
    let listener = Listener::start();
    let dir = tempfile::TempDir::new().expect("tempdir");
    let config_dir = dir.path().join("config").join("rune");
    std::fs::create_dir_all(&config_dir).expect("mkdir");
    // Private, as Rune creates it: `ask` opens its session before the first
    // request, and a session refuses a configuration directory others can read.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        for private in [dir.path().join("config"), config_dir.clone()] {
            std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700))
                .expect("private configuration directory");
        }
    }
    std::fs::write(
        config_dir.join("config.toml"),
        format!(
            r#"
offline = true
web_tools = true
provider = "chat_completions"
base_url = "{}"
api_key_env = "RUNE_CLI_TEST_KEY"
[models]
chat_completions = "configured-model"
[limits]
provider_request_timeout_ms = 1000
"#,
            REMOTE_BASE_URL.1
        ),
    )
    .expect("write config");

    let run_with_config = |args: &[&str]| {
        Command::new(binary())
            .isolated_env()
            .env("HOME", dir.path())
            .env("RUNE_HOME", dir.path().join("state"))
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("XDG_DATA_HOME", dir.path().join("data"))
            .env("RUNE_CLI_TEST_KEY", "sk-test")
            .current_dir(dir.path())
            .args(args)
            .output()
            .expect("run binary")
    };

    let models = run_with_config(&["models"]);
    assert!(models.status.success(), "{models:?}");
    assert!(
        String::from_utf8_lossy(&models.stdout).contains("configured-model"),
        "{models:?}"
    );
    assert!(models.stderr.is_empty(), "{models:?}");

    let ask = run_with_config(&["ask", "hi"]);
    assert_eq!(ask.status.code(), Some(1), "{ask:?}");
    let stderr = String::from_utf8_lossy(&ask.stderr);
    assert!(stderr.contains("outbound requests are disabled"), "{ask:?}");
    assert!(!stderr.contains("could not parse"), "{ask:?}");
    assert_eq!(
        listener.count(),
        0,
        "the offline user file allowed a request"
    );
}

#[test]
fn a_model_named_after_the_command_is_used() {
    let listener = Listener::start();
    let out = run_against(
        &listener,
        None,
        &[REMOTE_BASE_URL],
        &["ask", "--model", "m", "--offline", "hi"],
    );
    assert!(
        !out.stderr.contains("no model is selected"),
        "the model after the command was ignored: {}",
        out.stderr
    );
}

#[test]
fn a_limit_after_the_command_is_applied() {
    let out = run(&["limits", "--limit", "max_agent_steps=5", "--json"]);
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    let value: serde_json::Value = serde_json::from_str(&out.stdout).expect("valid json");
    let row = value["limits"]
        .as_array()
        .expect("limits array")
        .iter()
        .find(|row| row["name"] == "max_agent_steps")
        .cloned()
        .expect("max_agent_steps");
    assert_eq!(row["value"], 5);
    assert_eq!(row["source"], "command_line");
}

#[test]
fn listing_models_offline_reports_the_configured_model_without_a_request() {
    // Offline is honoured however it is given: the global flag, the flag after
    // the command, or the environment.
    let listener = Listener::start();
    for (env, args) in [
        (vec![], vec!["--offline", "models"]),
        (vec![], vec!["models", "--offline"]),
        (vec![("RUNE_OFFLINE", "1")], vec!["models"]),
    ] {
        let out = run_against(&listener, Some("configured-model"), &env, &args);
        assert_eq!(out.status, Some(0), "{args:?} {env:?}: {}", out.stderr);
        assert!(
            out.stdout.contains("configured-model"),
            "{args:?} {env:?}: {}",
            out.stdout
        );
    }
    assert_eq!(
        listener.count(),
        0,
        "an offline listing reached the endpoint"
    );
}

#[test]
fn models_explain_names_the_rule_for_each_setting() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
    let explain = |args: &[&str]| {
        config_mutation_command(root)
            .env("RUNE_PROVIDER", "deepseek")
            .env("RUNE_MODEL", "deepseek-flash")
            .args(args)
            .output()
            .expect("models --explain")
    };

    let out = explain(&["--offline", "models", "--explain"]);
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.lines().any(|line| line.contains("thinking_format")
            && line.contains("deepseek")
            && line.contains("preset deepseek")),
        "{stdout}"
    );
    assert!(stdout.contains("model     deepseek-flash"), "{stdout}");

    let out = explain(&["--offline", "models", "--explain", "--json"]);
    assert!(out.status.success(), "{out:?}");
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid json");
    assert_eq!(value["provider"], "deepseek");
    assert_eq!(value["model"], "deepseek-flash");
    assert_eq!(value["compat"].as_array().map(Vec::len), Some(23));
    assert!(value["traits"].as_array().is_some_and(|rows| {
        rows.iter()
            .any(|row| row["field"] == "family" && row["value"] == "deepseek")
    }));
}

/// Runs `rune connect` for a machine caller, with or without the key exported.
/// Offline, so the vendor is not contacted with a made-up key.
fn connect_json(key: Option<&str>) -> (Output, tempfile::TempDir) {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let mut command = Command::new(binary());
    command
        .args(["--offline", "connect", "anthropic", "--json"])
        .env("RUNE_HOME", dir.path().join("state"))
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("XDG_DATA_HOME", dir.path().join("data"))
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("RUNE_API_KEY_ENV")
        .env_remove("RUNE_PROVIDER")
        .env_remove("RUNE_BASE_URL")
        .env_remove("RUNE_MODEL");
    if let Some(key) = key {
        command.env("ANTHROPIC_API_KEY", key);
    }
    let output = command.output().expect("run binary");
    let out = Output {
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    };
    (out, dir)
}

#[test]
fn connecting_without_a_credential_fails_and_saves_nothing() {
    // A machine caller with no key is refused, rather than told it connected
    // and left with a selection that no request can use.
    let (out, dir) = connect_json(None);
    assert_eq!(out.status, Some(1), "stdout: {}", out.stdout);
    assert!(out.stderr.contains("no API key found"), "{}", out.stderr);
    assert!(out.stdout.is_empty(), "{}", out.stdout);
    assert!(
        !dir.path()
            .join("config")
            .join("rune")
            .join("config.toml")
            .exists(),
        "the selection was saved without a credential"
    );
}

#[test]
fn connecting_with_the_key_exported_succeeds() {
    let (out, _dir) = connect_json(Some("sk-ant-test"));
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    let value: serde_json::Value = serde_json::from_str(&out.stdout).expect("valid json");
    assert_eq!(value["provider"], "anthropic");
    assert_eq!(value["model"], "claude-sonnet-5-6");
    assert_eq!(value["checked"], false);
    assert!(value.get("next_step").is_none(), "{value}");
    assert!(!out.stdout.contains("sk-ant-test"), "{}", out.stdout);
}

#[test]
fn an_alias_or_a_number_connects_under_the_preset_name() {
    for (named, preset, variable, endpoint) in [
        (
            "kimi",
            "moonshot",
            "MOONSHOT_API_KEY",
            "https://api.moonshot.ai/v1",
        ),
        (
            "5",
            "deepseek",
            "DEEPSEEK_API_KEY",
            "https://api.deepseek.com",
        ),
    ] {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let output = Command::new(binary())
            .args(["--offline", "connect", named, "--json"])
            .isolated_env()
            .env("HOME", dir.path())
            .env("RUNE_HOME", dir.path().join("state"))
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("XDG_DATA_HOME", dir.path().join("data"))
            .env(variable, "scratch-key")
            .output()
            .expect("run binary");
        assert!(
            output.status.success(),
            "{named}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid json");
        assert_eq!(value["provider"], preset, "{named}");
        let saved =
            std::fs::read_to_string(dir.path().join("config").join("rune").join("config.toml"))
                .expect("config written");
        assert!(
            saved.contains(&format!("provider = \"{preset}\"")),
            "{named}: {saved}"
        );
        assert!(
            saved.contains(&format!("base_url = \"{endpoint}\"")),
            "{named}: {saved}"
        );
    }
}

/// Types a key into a `rune connect` that asks for one, which is then stored.
fn give_key(child: &mut std::process::Child, key: &str) {
    use std::io::Write as _;

    let mut input = child.stdin.take().expect("input");
    input
        .write_all(format!("{key}\n").as_bytes())
        .expect("typed");
}

#[test]
fn concurrent_connect_processes_preserve_both_credentials_after_reopening() {
    use rune_core::paths::{self, Paths};
    use std::process::Stdio;
    use std::time::Duration;

    let dir = tempfile::tempdir().expect("scratch home");
    let home = dir.path().to_str().expect("utf8");
    let state = dir.path().join("state");
    let resolved = Paths::resolve(
        Some(home),
        None,
        None,
        None,
        Some(state.to_str().expect("utf8")),
    );
    paths::create_dir_private(&resolved.state_root).expect("state");
    let lock = paths::lock_private(&resolved.credentials_lock()).expect("hold lock");

    let mut children = Vec::new();
    for (provider, value) in [
        ("anthropic", "scratch-anthropic"),
        ("opencode", "scratch-opencode"),
    ] {
        // Each profile has its own selection config; credentials share the
        // state root. This isolates credential concurrency from config writes.
        let mut child = Command::new(binary())
            .args(["--offline", "connect", provider])
            .isolated_env()
            .env("HOME", dir.path())
            .env("RUNE_HOME", &state)
            .env("XDG_CONFIG_HOME", dir.path().join(provider))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("connect process");
        give_key(&mut child, value);
        children.push(child);
    }
    std::thread::sleep(Duration::from_millis(200));
    let blocked: Vec<_> = children
        .iter_mut()
        .map(|child| child.try_wait().expect("status").is_none())
        .collect();
    // A writer must read only after acquiring the lock, or this entry is lost.
    let body = serde_json::json!({
        "version": 1,
        "entries": { "holder": { "value": "scratch-holder" } }
    });
    paths::write_private_atomic(&resolved.credentials_file(), &body.to_string())
        .expect("holder update");
    drop(lock);
    for child in children {
        let output = child.wait_with_output().expect("connect result");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert!(
        blocked.into_iter().all(|waiting| waiting),
        "connect bypassed the held lock"
    );

    let reopened = Paths::resolve(
        Some(home),
        None,
        None,
        None,
        Some(state.to_str().expect("utf8")),
    );
    let providers = rune_net::auth::stored_providers(&reopened).expect("reopen");
    assert_eq!(providers, ["anthropic", "holder", "opencode"]);
    let stored: serde_json::Value = serde_json::from_str(
        &paths::read_private(
            &reopened.credentials_file(),
            rune_net::auth::MAX_CREDENTIAL_FILE_BYTES,
        )
        .expect("read")
        .expect("file"),
    )
    .expect("complete JSON");
    for (provider, value) in [
        ("anthropic", "scratch-anthropic"),
        ("opencode", "scratch-opencode"),
        ("holder", "scratch-holder"),
    ] {
        assert_eq!(stored["entries"][provider]["value"], value);
    }
}

#[cfg(unix)]
#[test]
fn connecting_in_a_fresh_home_creates_private_state_and_opens_a_session() {
    use std::os::unix::fs::PermissionsExt as _;

    // Set the umask in a child shell so parallel tests keep their own mask.
    for mask in ["022", "002"] {
        for xdg in [false, true] {
            let dir = tempfile::tempdir().expect("fresh home");
            let state = dir.path().join(if xdg {
                "state/rune"
            } else {
                ".local/state/rune"
            });
            let command = || {
                let mut command = Command::new("sh");
                command
                    .args(["-c", r#"umask "$1"; shift; exec "$@""#, "rune-test", mask])
                    .arg(binary())
                    .isolated_env()
                    .with_external_programs()
                    .env("HOME", dir.path())
                    .current_dir(dir.path());
                if xdg {
                    command.env("XDG_STATE_HOME", dir.path().join("state"));
                }
                command
            };
            assert!(!state.exists(), "the home already has Rune state");

            let mut child = command()
                .args(["--offline", "connect", "anthropic"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("connect");
            give_key(&mut child, "sk-ant-test");
            let connected = child.wait_with_output().expect("connect");
            assert!(
                connected.status.success(),
                "umask {mask}, xdg {xdg}: {}",
                String::from_utf8_lossy(&connected.stderr)
            );
            for (path, mode) in [
                (state.clone(), 0o700),
                (state.join("credentials.json"), 0o600),
            ] {
                assert_eq!(
                    std::fs::metadata(&path)
                        .expect("metadata")
                        .permissions()
                        .mode()
                        & 0o777,
                    mode,
                    "{} with umask {mask}, xdg {xdg}",
                    path.display()
                );
            }

            // No key in the environment: the session must use the stored one.
            // EOF ends it after startup, without needing a live provider.
            let session = command()
                .args(["--offline", "--model", "claude-test"])
                .stdin(std::process::Stdio::null())
                .output()
                .expect("open session");
            assert!(
                session.status.success(),
                "umask {mask}, xdg {xdg}: {}",
                String::from_utf8_lossy(&session.stderr)
            );
            assert!(
                String::from_utf8_lossy(&session.stdout).contains("session "),
                "the session was not announced"
            );
            let sessions: Vec<_> = std::fs::read_dir(state.join("sessions"))
                .expect("sessions directory")
                .collect::<Result<_, _>>()
                .expect("session entries");
            assert_eq!(sessions.len(), 1, "one session must have opened");
            let session_dir = camino::Utf8PathBuf::from_path_buf(sessions[0].path()).expect("utf8");
            let saved = rune_session::store::load_read_only(&session_dir).expect("session log");
            assert!(
                saved.events.iter().any(|frame| matches!(
                    &frame.event,
                    rune_session::event::SessionEvent::WorkspaceSet { .. }
                )),
                "the session did not record its workspace"
            );
        }
    }
}

#[test]
fn a_flag_the_command_does_not_take_is_refused() {
    let out = run(&["models", "--nonsense"]);
    assert_eq!(out.status, Some(1));
    assert!(
        out.stderr.contains("not a flag of `rune models`"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("hint:"), "{}", out.stderr);
}

#[test]
fn interactive_connect_offers_endpoint_models_and_saves_the_choice() {
    use std::io::{Read as _, Write as _};
    use std::process::Stdio;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
    let address = listener.local_addr().expect("address");
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("request");
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .expect("timeout");
        let mut request = [0; 4096];
        let read = stream.read(&mut request).expect("read request");
        assert!(String::from_utf8_lossy(&request[..read]).starts_with("GET /v1/models "));
        let body = r#"{"data":[{"id":"first-model"},{"id":"chosen-model"}]}"#;
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).expect("response");
    });
    let dir = tempfile::tempdir().expect("tempdir");
    let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
    let mut child = config_mutation_command(root)
        .args(["connect", "chat_completions"])
        .env("RUNE_BASE_URL", format!("http://{address}/v1"))
        .env("RUNE_PROVIDER", "chat_completions")
        .env("OPENAI_API_KEY", "test-key")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("connect");
    child
        .stdin
        .take()
        .expect("input")
        .write_all(b"2\n")
        .expect("choice");
    let out = child.wait_with_output().expect("output");
    assert!(out.status.success(), "{out:?}");
    server.join().expect("server");
    let text = String::from_utf8(out.stdout).expect("text");
    assert!(
        text.contains("first-model") && text.contains("chosen-model"),
        "{text}"
    );
    assert!(!text.contains("No model is selected"), "{text}");
    let stored: toml::Table = toml::from_str(
        &std::fs::read_to_string(root.join("config/rune/config.toml")).expect("config"),
    )
    .expect("toml");
    assert_eq!(
        stored["models"]["chat_completions"].as_str(),
        Some("chosen-model")
    );
}

#[test]
fn malformed_user_config_names_the_field_for_provider_commands() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
    let path = root.join("config/rune/config.toml");
    rune_core::paths::create_dir_private(path.parent().expect("parent")).expect("directory");
    rune_core::paths::write_private(&path, "offline = 'maybe'\n").expect("config");
    for args in [
        vec!["auth"],
        vec!["auth", "--json"],
        vec!["ask", "hello"],
        vec!["review"],
        vec!["--accessible"],
        vec!["models"],
    ] {
        let out = config_mutation_command(root)
            .args(&args)
            .output()
            .expect("command");
        assert!(!out.status.success(), "{args:?}: {out:?}");
        let error = String::from_utf8(out.stderr).expect("stderr");
        assert!(
            error.contains("user configuration")
                && error.contains("offline = 'maybe'")
                && error.contains("rune doctor"),
            "{args:?}: {error}"
        );
        assert!(!error.contains("no model provider is connected"), "{error}");
    }
    let doctor = config_mutation_command(root)
        .args(["doctor", "--json"])
        .output()
        .expect("doctor");
    let report: serde_json::Value = serde_json::from_slice(&doctor.stdout).expect("doctor report");
    assert!(
        report.to_string().contains("expected a boolean"),
        "{report}"
    );

    // An unknown key costs only itself, and doctor names it.
    rune_core::paths::write_private(&path, "model = 'wrong-key'\n").expect("config");
    let doctor = config_mutation_command(root)
        .args(["doctor", "--json"])
        .output()
        .expect("doctor");
    let report = String::from_utf8_lossy(&doctor.stdout);
    assert!(report.contains("unknown key model"), "{report}");
    assert!(report.contains("did you mean models?"), "{report}");
}

#[test]
fn trace_flag_writes_pairs_for_an_ask_run() {
    use rune_testkit::scripted::{ScriptedProvider, Turn};

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().canonicalize().expect("canonical root");
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::write(workspace.join("a.txt"), "alpha\n").expect("a.txt");
    let provider = ScriptedProvider::start(vec![
        Turn::call("c1", "read_file", r#"{"path":"a.txt"}"#),
        Turn::text("done"),
    ]);
    let trace = root.join("trace");
    let output = Command::new(binary())
        .isolated_env()
        .env("HOME", root.join("home"))
        .env("RUNE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("xdg-state"))
        .env("RUNE_PROVIDER", "chat_completions")
        .env("RUNE_BASE_URL", provider.base_url())
        .env("RUNE_MODEL", "scripted")
        .env("RUNE_API_KEY_ENV", "RUNE_TRACE_TEST_KEY")
        .env("RUNE_TRACE_TEST_KEY", "test-key")
        .current_dir(&workspace)
        .arg("--trace")
        .arg(&trace)
        .args(["ask", "Read a.txt."])
        .output()
        .expect("ask");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("rune: tracing provider requests to")
            && stderr.contains("(credentials redacted)"),
        "{stderr}"
    );
    assert_eq!(provider.request_count(), 2);

    let mut names: Vec<String> = std::fs::read_dir(&trace)
        .expect("trace directory")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .into_string()
                .expect("name")
        })
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "0001-request.json",
            "0001-response.txt",
            "0002-request.json",
            "0002-response.txt",
        ]
    );
    for name in &names {
        let text = std::fs::read_to_string(trace.join(name)).expect("trace file");
        assert!(!text.contains("test-key"), "{name} holds the credential");
    }
    let request: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(trace.join("0002-request.json")).expect("request"),
    )
    .expect("request json");
    assert!(
        request["url"]
            .as_str()
            .expect("url")
            .ends_with("/chat/completions")
    );
    assert_eq!(request["headers"]["authorization"], "[REDACTED]");
    assert_eq!(request["body"]["model"], "scripted");
    let response = std::fs::read_to_string(trace.join("0001-response.txt")).expect("response");
    assert!(response.starts_with("status: 200\n\n"), "{response}");
    assert!(response.contains("read_file"), "{response}");
}

/// Runs `rune config ...` against one user file.
fn config_command(
    root: &camino::Utf8Path,
    path: &camino::Utf8Path,
    args: &[&str],
) -> std::process::Output {
    config_mutation_command(root)
        .arg("config")
        .args(args)
        .env("RUNE_CONFIG", path)
        .output()
        .expect("config")
}

fn private_file(path: &camino::Utf8Path, text: &str) {
    rune_core::paths::create_dir_private(path.parent().expect("parent")).expect("parent");
    rune_core::paths::write_private(path, text).expect("write");
}

#[test]
fn config_set_edits_one_line_and_keeps_the_rest() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
    let path = root.join("custom/config.toml");
    let before = "# my settings\n\ntheme   =   \"light\"   # old\n  effort = 'low'\n\n[pre_tool_hook]\nname = \"guard\"\nargv = [\"true\"]\n";
    private_file(&path, before);
    let out = config_command(root, &path, &["set", "theme", "dark"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("set theme = \"dark\" in {path}\n")
    );
    let after = std::fs::read_to_string(&path).expect("read");
    assert_eq!(
        after,
        before.replace("theme   =   \"light\"   # old", "theme = \"dark\"")
    );

    // A value of the wrong type is refused and the file is left alone.
    let refused = config_command(root, &path, &["set", "offline", "maybe"]);
    assert!(!refused.status.success(), "{refused:?}");
    assert_eq!(std::fs::read_to_string(&path).expect("read"), after);

    let table = config_command(root, &path, &["set", "models", "x"]);
    assert!(!table.status.success());
    assert!(
        String::from_utf8_lossy(&table.stderr)
            .contains("models is not a single value; use rune config edit"),
        "{table:?}"
    );

    let typo = config_command(root, &path, &["set", "permision_mode", "ask"]);
    assert_eq!(typo.status.code(), Some(2), "{typo:?}");
    let stderr = String::from_utf8_lossy(&typo.stderr);
    assert!(
        stderr.contains("unknown setting permision_mode"),
        "{stderr}"
    );
    assert!(stderr.contains("did you mean permission_mode?"), "{stderr}");
    assert_eq!(std::fs::read_to_string(&path).expect("read"), after);
}

#[test]
fn config_set_gives_a_model_its_window() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
    let path = root.join("custom/config.toml");
    let key = "models.ollama.context_window";
    // The model is named alone, in a table, and with a window already.
    for (before, after) in [
        (
            "# mine
[models]
ollama = \"qwen3:8b\"
groq = \"m\"
",
            "# mine
[models]
ollama = { context_window = 64000, id = \"qwen3:8b\" }
groq = \"m\"
",
        ),
        (
            "[models.ollama]
id = \"qwen3:8b\" # small

[limits]
list_entries = 5
",
            "[models.ollama]
id = \"qwen3:8b\" # small
context_window = 64000

[limits]
list_entries = 5
",
        ),
        (
            "[models.ollama]
id = \"qwen3:8b\"
context_window = 9000
",
            "[models.ollama]
id = \"qwen3:8b\"
context_window = 64000
",
        ),
    ] {
        private_file(&path, before);
        let out = config_command(root, &path, &["set", key, "64_000"]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!(
                "set {key} = 64000 in {path}
"
            )
        );
        assert_eq!(std::fs::read_to_string(&path).expect("read"), after);
        let got = config_command(root, &path, &["get", key]);
        assert_eq!(
            String::from_utf8_lossy(&got.stdout),
            "64000
",
            "{got:?}"
        );
    }

    let kept = std::fs::read_to_string(&path).expect("read");
    for (arguments, says) in [
        (&["set", key, "128k"][..], "write it out: 128000, not 128k"),
        (&["set", key, "0"], "from 1000 to 100000000"),
        (&["set", key, "1.5"], "from 1000 to 100000000"),
        (&["set", key, "128"], "from 1000 to 100000000"),
        (&["set", key, "99999999999999999999"], "from 1000 to"),
        (
            &["set", "models.groq.context_window", "64000"],
            "names no model for groq",
        ),
        (
            &["set", "context_window", "64000"],
            "rune config set models.<provider>.context_window",
        ),
        (&["get", "models.groq.context_window"], "is not set"),
    ] {
        let refused = config_command(root, &path, arguments);
        assert!(!refused.status.success(), "{arguments:?}: {refused:?}");
        let said = String::from_utf8_lossy(&refused.stderr);
        assert!(said.contains(says), "{arguments:?}: {said}");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), kept);
    }

    let out = config_command(root, &path, &["unset", key]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        std::fs::read_to_string(&path).expect("read"),
        "[models.ollama]
id = \"qwen3:8b\"
"
    );
    let again = config_command(root, &path, &["unset", key]);
    assert!(!again.status.success(), "{again:?}");
}

#[test]
fn config_set_inserts_before_the_first_table() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
    let path = root.join("custom/config.toml");
    private_file(
        &path,
        "# top\neffort = \"low\"\n\n[pre_tool_hook]\nname = \"guard\"\nargv = [\"true\"]\n",
    );
    let out = config_command(root, &path, &["set", "offline", "yes"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        std::fs::read_to_string(&path).expect("read"),
        "# top\neffort = \"low\"\noffline = true\n\n[pre_tool_hook]\nname = \"guard\"\nargv = [\"true\"]\n"
    );

    // A file of comments only gets the line at the top.
    let comments = root.join("custom/comments.toml");
    private_file(&comments, "# one\n# two\n");
    let out = config_command(root, &comments, &["set", "theme", "dark"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        std::fs::read_to_string(&comments).expect("read"),
        "theme = \"dark\"\n# one\n# two\n"
    );
}

#[test]
fn config_unset_removes_the_line() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
    let path = root.join("custom/config.toml");
    private_file(&path, "# keep\ntheme = \"dark\"\neffort = \"low\"\n");
    let out = config_command(root, &path, &["unset", "theme"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        std::fs::read_to_string(&path).expect("read"),
        "# keep\neffort = \"low\"\n"
    );
    let again = config_command(root, &path, &["unset", "theme"]);
    assert!(!again.status.success());
    assert!(
        String::from_utf8_lossy(&again.stderr).contains(&format!("theme is not set in {path}")),
        "{again:?}"
    );
}

#[test]
fn config_get_prints_value_and_source_json() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
    let path = root.join("custom/config.toml");
    private_file(&path, "theme = \"dark\"\nbogus_key = 1\n");
    let text = config_command(root, &path, &["get", "theme"]);
    assert!(text.status.success(), "{text:?}");
    assert_eq!(String::from_utf8_lossy(&text.stdout), "dark\n");
    let json = config_command(root, &path, &["get", "theme", "--json"]);
    assert!(json.status.success(), "{json:?}");
    let value: serde_json::Value = serde_json::from_slice(&json.stdout).expect("json");
    assert_eq!(
        value,
        serde_json::json!({"key": "theme", "value": "dark", "source": "user"})
    );
    let unknown = config_command(root, &path, &["get", "them"]);
    assert_eq!(unknown.status.code(), Some(2), "{unknown:?}");
    let stderr = String::from_utf8_lossy(&unknown.stderr);
    assert!(stderr.contains("unknown setting them"), "{stderr}");
    assert!(stderr.contains("did you mean theme?"), "{stderr}");
}

#[test]
fn config_path_honours_rune_config() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
    let path = root.join("elsewhere/settings.toml");
    let text = config_command(root, &path, &["path"]);
    assert!(text.status.success(), "{text:?}");
    assert_eq!(String::from_utf8_lossy(&text.stdout), format!("{path}\n"));
    let json = config_command(root, &path, &["path", "--json"]);
    assert!(json.status.success(), "{json:?}");
    let value: serde_json::Value = serde_json::from_slice(&json.stdout).expect("json");
    assert_eq!(value["path"], path.as_str());
    assert!(
        value["project"]
            .as_str()
            .is_some_and(|project| project.ends_with(".rune.toml")),
        "{value}"
    );
}

/// Runs `rune projects` in `workspace`, with state under it.
fn projects(workspace: &std::path::Path, args: &[&str]) -> Output {
    let output = Command::new(binary())
        .isolated_env()
        .arg("projects")
        .args(args)
        .env("HOME", workspace)
        .env("RUNE_HOME", workspace.join("state"))
        .env("XDG_CONFIG_HOME", workspace.join("config"))
        .env("XDG_DATA_HOME", workspace.join("data"))
        .current_dir(workspace)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run binary");
    Output {
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

const PROJECT_HOOKS: &str = "[[hooks]]\nevent = 'pre_tool'\nname = 'guard'\n\
    argv = ['/bin/sh', '-c', 'echo checked']\n\
    [[hooks]]\nevent = 'turn_end'\nname = 'lint'\nargv = ['/bin/sh', 'lint.sh']\n";

fn write_project_hooks(workspace: &std::path::Path, body: &str) {
    std::fs::create_dir_all(workspace.join(".rune")).expect("project directory");
    std::fs::write(workspace.join(".rune/hooks.toml"), body).expect("hooks file");
}

fn explain_in(workspace: &std::path::Path, action: &str) -> serde_json::Value {
    let output = Command::new(binary())
        .isolated_env()
        .args(["permissions", "--explain", action, "--json"])
        .env("HOME", workspace)
        .env("RUNE_HOME", workspace.join("state"))
        .env("XDG_CONFIG_HOME", workspace.join("config"))
        .env("XDG_DATA_HOME", workspace.join("data"))
        .current_dir(workspace)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run binary");
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).expect("JSON")
}

#[test]
fn projects_approve_lists_and_approves_project_allow_rules() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    std::fs::write(
        dir.path().join(".rune.toml"),
        "[[permission.rules]]\ntool = 'shell'\nmatch = 'curl*'\ndecision = 'allow'\n\n\
         [[permission.rules]]\ntool = 'shell'\nmatch = 'rm *'\ndecision = 'deny'\n",
    )
    .expect("project file");
    let status = projects(dir.path(), &["status"]);
    assert!(
        status
            .stdout
            .contains("project allow rules: not approved\n  allow shell \"curl*\"\n"),
        "{}",
        status.stdout
    );
    assert!(!status.stdout.contains("rm *"), "{}", status.stdout);
    // The deny applies at once; the allow does not.
    assert_eq!(explain_in(dir.path(), "shell:rm -rf x")["outcome"], "deny");
    let curl = explain_in(dir.path(), "shell:curl https://example.com");
    assert_eq!(curl["outcome"], "ask", "{curl}");

    let refused = projects(dir.path(), &["approve"]);
    assert_eq!(refused.status, Some(0), "{}", refused.stderr);
    assert!(
        refused.stdout.contains(
            "project allow rules not approved: pass --yes to approve them without a prompt"
        ),
        "{}",
        refused.stdout
    );
    let approved = projects(dir.path(), &["approve", "--yes"]);
    assert_eq!(approved.status, Some(0), "{}", approved.stderr);
    assert!(
        approved
            .stdout
            .contains("approved the allow rules in .rune.toml"),
        "{}",
        approved.stdout
    );
    let status = projects(dir.path(), &["status"]);
    assert!(
        status.stdout.contains("project allow rules: approved\n"),
        "{}",
        status.stdout
    );
    let curl = explain_in(dir.path(), "shell:curl https://example.com");
    assert_eq!(curl["outcome"], "allow", "{curl}");
    assert_eq!(curl["source"], "project", "{curl}");
}

#[test]
fn projects_show_the_workspace_as_a_person_writes_it() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let approved = projects(dir.path(), &["approve", "--yes"]);
    assert_eq!(approved.status, Some(0), "{}", approved.stderr);
    let status = projects(dir.path(), &["status"]);
    assert_eq!(status.status, Some(0), "{}", status.stderr);
    for output in [&approved.stdout, &status.stdout] {
        assert!(!output.contains("\\\\?\\"), "{output}");
    }
    let name = dir
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .expect("name");
    assert!(status.stdout.contains(name), "{}", status.stdout);
}

#[test]
fn projects_status_lists_project_hook_commands() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let none = projects(dir.path(), &["status"]);
    assert_eq!(none.status, Some(0), "{}", none.stderr);
    assert!(
        none.stdout.contains("project hooks: none\n"),
        "{}",
        none.stdout
    );

    write_project_hooks(dir.path(), PROJECT_HOOKS);
    let out = projects(dir.path(), &["status"]);
    assert_eq!(out.status, Some(0), "{}", out.stderr);
    assert!(
        out.stdout.contains(
            "project hooks: not approved (2 hooks)\n  pre_tool guard: /bin/sh -c \"echo checked\"\n  turn_end lint: /bin/sh lint.sh\n"
        ),
        "{}",
        out.stdout
    );

    write_project_hooks(dir.path(), "model = 'other'\n");
    let malformed = projects(dir.path(), &["status"]);
    assert_eq!(malformed.status, Some(0), "{}", malformed.stderr);
    assert!(
        malformed
            .stdout
            .contains("project hooks: none\n  .rune/hooks.toml was ignored: "),
        "{}",
        malformed.stdout
    );
}

#[test]
fn projects_approve_without_a_terminal_needs_yes() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    write_project_hooks(dir.path(), PROJECT_HOOKS);

    let refused = projects(dir.path(), &["approve"]);
    assert_eq!(refused.status, Some(0), "{}", refused.stderr);
    assert!(refused.stdout.contains("approved "), "{}", refused.stdout);
    assert!(
        refused
            .stdout
            .contains("  pre_tool guard: /bin/sh -c \"echo checked\"\n"),
        "{}",
        refused.stdout
    );
    assert!(
        refused
            .stdout
            .contains("project hooks not approved: pass --yes to approve them without a prompt"),
        "{}",
        refused.stdout
    );
    let status = projects(dir.path(), &["status"]);
    assert!(status.stdout.contains(": approved\n"), "{}", status.stdout);
    assert!(
        status
            .stdout
            .contains("project hooks: not approved (2 hooks)"),
        "{}",
        status.stdout
    );

    let approved = projects(dir.path(), &["approve", "--yes"]);
    assert_eq!(approved.status, Some(0), "{}", approved.stderr);
    let status = projects(dir.path(), &["status"]);
    assert!(
        status.stdout.contains("project hooks: approved\n"),
        "{}",
        status.stdout
    );

    // One changed argument needs approval again.
    write_project_hooks(dir.path(), &PROJECT_HOOKS.replace("lint.sh", "lint2.sh"));
    let status = projects(dir.path(), &["status"]);
    assert!(
        status
            .stdout
            .contains("project hooks: not approved (2 hooks)"),
        "{}",
        status.stdout
    );

    assert_eq!(projects(dir.path(), &["approve", "--yes"]).status, Some(0));
    let reset = projects(dir.path(), &["reset"]);
    assert_eq!(reset.status, Some(0), "{}", reset.stderr);
    let status = projects(dir.path(), &["status"]);
    assert!(
        status
            .stdout
            .contains("project hooks: not approved (2 hooks)"),
        "{}",
        status.stdout
    );
}

/// Runs `rune keys` with a config root that holds `keys` as `keys.toml`.
fn keys(file: Option<&str>, args: &[&str]) -> (Output, std::path::PathBuf) {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let config = dir.path().join("config").join("rune");
    std::fs::create_dir_all(&config).expect("config root");
    let path = config.join("keys.toml");
    if let Some(text) = file {
        std::fs::write(&path, text).expect("keys file");
    }
    let output = Command::new(binary())
        .arg("keys")
        .args(args)
        .env("RUNE_HOME", dir.path().join("state"))
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("XDG_DATA_HOME", dir.path().join("data"))
        .output()
        .expect("run binary");
    let output = Output {
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    };
    (output, path)
}

#[test]
fn keys_lists_every_action() {
    let (output, _) = keys(None, &["--json"]);
    assert_eq!(output.status, Some(0), "{}", output.stderr);
    let rows: Vec<serde_json::Value> = serde_json::from_str(&output.stdout).expect("json");
    assert_eq!(rows.len(), rune_term::keys::ACTIONS.len());
    let queue = rows
        .iter()
        .find(|row| row["id"] == "queue")
        .expect("queue row");
    assert_eq!(queue["context"], "turn");
    assert_eq!(queue["keys"], serde_json::json!(["tab"]));
    assert!(queue["summary"].is_string());

    let (output, path) = keys(Some("queue = \"ctrl+q\"\n"), &[]);
    assert_eq!(output.status, Some(0), "{}", output.stderr);
    let mut lines = output.stdout.lines();
    assert_eq!(
        lines.next(),
        Some(format!("keys file: {} (present)", path.display()).as_str())
    );
    let row = lines
        .find(|line| line.starts_with("queue "))
        .expect("queue row");
    assert_eq!(
        row,
        format!(
            "{:<20} {:<9} ctrl+q  queue the draft for after this turn",
            "queue", "turn"
        )
    );

    let (output, _) = keys(None, &[]);
    assert!(
        output.stdout.starts_with("keys file: "),
        "{}",
        output.stdout
    );
    assert!(
        output
            .stdout
            .lines()
            .next()
            .unwrap_or_default()
            .ends_with(" (absent)")
    );
}

#[test]
fn an_invalid_keys_file_fails_with_the_path() {
    let (output, path) = keys(Some("transcript = \"ctrl+r\"\n"), &[]);
    assert_eq!(output.status, Some(1), "{}", output.stdout);
    assert!(
        output.stderr.contains(
            "`ctrl+r` is bound to both `history_search` and `transcript` in the editor keys"
        ),
        "{}",
        output.stderr
    );
    assert!(
        output
            .stderr
            .contains(&format!("fix {} or remove it", path.display())),
        "{}",
        output.stderr
    );
}

#[test]
fn sessions_prune_requires_older_than() {
    let out = run(&["sessions", "prune"]);
    assert_ne!(out.status, Some(0), "{}", out.stdout);
    assert!(
        out.stderr
            .contains("--older-than is required; nothing is pruned automatically"),
        "{}",
        out.stderr
    );
}

/// Saves a session under each name, last used at the time beside it, or now.
fn save_sessions(paths: &rune_core::paths::Paths, sessions: &[(&str, Option<u64>)]) {
    use rune_core::id::SessionId;
    use rune_session::{SessionEvent, SessionStore};

    for (raw, age) in sessions {
        let id: SessionId = raw.parse().expect("session id");
        let store = SessionStore::create(paths, &id).expect("create session");
        store
            .append(SessionEvent::UserMessage {
                text: format!("prompt {raw}"),
            })
            .expect("save message");
        drop(store);
        if let Some(stamp) = age {
            let log = paths.session_dir(&id).join("events.jsonl");
            let text = std::fs::read_to_string(&log).expect("log");
            let mut rewritten = String::new();
            for line in text.lines() {
                let mut frame: serde_json::Value = serde_json::from_str(line).expect("frame");
                frame["timestamp_ms"] = serde_json::json!(stamp);
                rewritten.push_str(&frame.to_string());
                rewritten.push('\n');
            }
            std::fs::write(&log, rewritten).expect("rewrite");
        }
    }
}

/// A file another program has open cannot be removed there.
#[cfg(windows)]
#[test]
fn a_session_that_cannot_be_removed_does_not_keep_the_others() {
    use camino::Utf8PathBuf;
    use rune_core::paths::Paths;
    use std::os::windows::fs::OpenOptionsExt as _;

    let dir = tempfile::TempDir::new().expect("tempdir");
    let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf-8 path");
    let paths = Paths {
        state_root: root.join("state"),
        config_root: root.join("config/rune"),
        data_root: root.join("data/rune"),
    };
    save_sessions(
        &paths,
        &[
            ("pruneold0001", Some(3_000)),
            ("pruneheld001", Some(2_000)),
            ("pruneold0002", Some(1_000)),
        ],
    );
    let held = paths.session_dir(&"pruneheld001".parse().expect("id"));
    let notes = held.join("notes.txt");
    std::fs::write(&notes, "open elsewhere").expect("file");
    let _open = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&notes)
        .expect("held open");
    let out = Command::new(binary())
        .args(["sessions", "prune", "--older-than", "30"])
        .env("RUNE_HOME", &paths.state_root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .output()
        .expect("run binary");
    let said = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    for line in [
        "removed pruneold0001",
        "could not remove pruneheld001: ",
        "removed pruneold0002",
        "2 sessions, ",
    ] {
        assert!(said.contains(line), "{line}: {out:?}");
    }
}

#[test]
fn sessions_prune_dry_run_lists_old_sessions() {
    use camino::Utf8PathBuf;
    use rune_core::{id::SessionId, paths::Paths};

    let dir = tempfile::TempDir::new().expect("tempdir");
    let root = Utf8PathBuf::from_path_buf(dir.path().canonicalize().expect("canonical tempdir"))
        .expect("utf-8 path");
    let paths = Paths {
        state_root: root.join("state"),
        config_root: root.join("config/rune"),
        data_root: root.join("data/rune"),
    };
    // One recent session and two from long ago, the older one older still.
    let sessions = [
        ("prunenew0001", None),
        ("pruneold0001", Some(2_000)),
        ("pruneold0002", Some(1_000)),
    ];
    save_sessions(&paths, &sessions);
    let prune = |args: &[&str]| {
        let out = Command::new(binary())
            .args(["sessions", "prune"])
            .args(args)
            .env("RUNE_HOME", &paths.state_root)
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .output()
            .expect("run binary");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let listed = prune(&["--older-than", "30", "--dry-run"]);
    assert!(listed.contains("would remove pruneold0001"), "{listed}");
    assert!(listed.contains("would remove pruneold0002"), "{listed}");
    assert!(!listed.contains("prunenew0001"), "{listed}");
    assert!(listed.contains("2 sessions, "), "{listed}");
    // Nothing was removed.
    for raw in ["prunenew0001", "pruneold0001", "pruneold0002"] {
        let id: SessionId = raw.parse().expect("id");
        assert!(paths.session_dir(&id).exists(), "{raw}");
    }
    // Keeping the two most recent leaves only the oldest to remove.
    let value: serde_json::Value =
        serde_json::from_str(&prune(&["--older-than", "30", "--keep", "2", "--json"]))
            .expect("json");
    assert_eq!(value["removed"], serde_json::json!(["pruneold0002"]));
    assert_eq!(value["dry_run"], false);
    let gone: SessionId = "pruneold0002".parse().expect("id");
    assert!(!paths.session_dir(&gone).exists());
    let kept: SessionId = "pruneold0001".parse().expect("id");
    assert!(paths.session_dir(&kept).exists());
}

/// Runs `rune doctor --json` against a chat-completions provider at `base`.
fn doctor_against(base: &str, extra: &[&str]) -> (Option<i32>, serde_json::Value) {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let output = Command::new(binary())
        .args(["doctor", "--json"])
        .args(extra)
        .env("RUNE_RELEASES_API", support::NO_RELEASE_LOOKUP)
        .env("RUNE_HOME", dir.path().join("state"))
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("XDG_DATA_HOME", dir.path().join("data"))
        .env("RUNE_PROVIDER", "chat_completions")
        .env("RUNE_BASE_URL", base)
        .env("RUNE_MODEL", "doctor-model")
        .env("RUNE_API_KEY_ENV", "RUNE_DOCTOR_TEST_KEY")
        .env("RUNE_DOCTOR_TEST_KEY", "wrong-key")
        .output()
        .expect("run binary");
    let report = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!(
            "doctor printed no report:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (output.status.code(), report)
}

fn check_named<'a>(report: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    report["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|check| check["name"] == name)
        .unwrap_or_else(|| panic!("no {name} check: {report}"))
}

#[test]
fn doctor_reports_a_refused_key() {
    use std::io::{Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
    let port = listener.local_addr().expect("address").port();
    let server = std::thread::spawn(move || {
        // Every request the doctor makes is refused.
        while let Ok((mut stream, _)) = listener.accept() {
            let mut buffer = [0_u8; 4096];
            let read = stream.read(&mut buffer).unwrap_or(0);
            if read == 0 {
                break;
            }
            let body = r#"{"error":{"message":"invalid api key"}}"#;
            let _ = write!(
                stream,
                "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            if String::from_utf8_lossy(&buffer[..read]).contains("x-stop") {
                break;
            }
        }
    });
    let (code, report) = doctor_against(&format!("http://127.0.0.1:{port}/v1"), &[]);
    assert_eq!(code, Some(1), "{report}");
    let provider = check_named(&report, "provider");
    assert_eq!(provider["outcome"], "fail", "{report}");
    assert!(
        provider["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("refused the key from $RUNE_DOCTOR_TEST_KEY")),
        "{report}"
    );
    // A key given in its place is used from then on, so nothing has to be unset.
    assert_eq!(
        provider["hint"],
        "correct $RUNE_DOCTOR_TEST_KEY, or run rune connect and give another key"
    );
    let _ = std::net::TcpStream::connect(("127.0.0.1", port))
        .and_then(|mut stream| stream.write_all(b"GET / HTTP/1.1\r\nx-stop: 1\r\n\r\n"));
    let _ = server.join();
}

#[test]
fn doctor_offline_contacts_nothing() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().expect("address").port();
    let (_, report) = doctor_against(&format!("http://127.0.0.1:{port}/v1"), &["--offline"]);
    assert!(
        listener.accept().is_err(),
        "the doctor opened a connection offline"
    );
    for name in ["update", "provider"] {
        assert_eq!(
            check_named(&report, name)["outcome"],
            "unknown",
            "{name}: {report}"
        );
    }
    assert!(
        check_named(&report, "network")["detail"]
            .as_str()
            .is_some_and(|detail| detail.ends_with("offline mode")),
        "{report}"
    );
}

#[test]
fn connect_json_without_a_name_lists_the_providers() {
    let out = run(&["connect", "--json"]);
    assert_eq!(out.status, Some(0), "{}", out.stderr);
    let listed: serde_json::Value = serde_json::from_str(&out.stdout).expect("JSON");
    let providers = listed["providers"].as_array().expect("providers");
    let named = |name: &str| {
        providers
            .iter()
            .find(|entry| entry["name"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("{name} missing: {listed}"))
    };
    assert_eq!(named("anthropic")["key_variable"], "ANTHROPIC_API_KEY");
    assert_eq!(named("ollama")["group"], "Local servers");
    assert_eq!(named("opencode-go")["implemented"], true);
}

#[test]
fn models_refresh_lists_the_configured_providers_models() {
    use rune_testkit::scripted::{ScriptedProvider, Turn};
    use std::io::{Read as _, Write as _};

    // A one-request catalog server: two providers, one of them this setup's.
    let catalog = r#"{"chat_completions":{"models":{"scripted":{"limit":{"context":64000,"output":4000}}}},"other":{"models":{}}}"#;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("address");
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut head = [0_u8; 4096];
        let _ = stream.read(&mut head);
        let reply = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{catalog}",
            catalog.len()
        );
        stream.write_all(reply.as_bytes()).expect("reply");
    });
    let provider = ScriptedProvider::start(vec![Turn::text("unused")]);
    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path();
    let output = Command::new(binary())
        .isolated_env()
        .env("HOME", dir.join("home"))
        .env("RUNE_HOME", dir.join("state"))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("RUNE_PROVIDER", "chat_completions")
        .env("RUNE_BASE_URL", provider.base_url())
        .env("RUNE_MODEL", "scripted")
        .env("RUNE_API_KEY_ENV", "RUNE_FIXTURE_KEY")
        .env("RUNE_FIXTURE_KEY", "fixture-key")
        .env("RUNE_MODELS_DEV_URL", format!("http://{address}/api.json"))
        .current_dir(dir)
        .args(["models", "--refresh"])
        .output()
        .expect("rune");
    server.join().expect("server");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.starts_with("catalog refreshed: 2 providers"),
        "{stdout}"
    );
    // The list that follows names the endpoint's model.
    assert!(stdout.contains("scripted"), "{stdout}");
}

#[test]
fn a_piped_session_refuses_what_needs_approval_instead_of_reading_an_answer() {
    use rune_testkit::scripted::{ScriptedProvider, Turn};
    use std::io::Write as _;

    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path();
    let provider = ScriptedProvider::start(vec![
        Turn::call(
            "c1",
            "shell",
            r#"{"action":"run","command":"echo piped > ran.txt"}"#,
        ),
        Turn::text("carried on"),
        Turn::text("second answer"),
    ]);
    let mut child = Command::new(binary())
        .isolated_env()
        .env("HOME", dir.join("home"))
        .env("RUNE_HOME", dir.join("state"))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("RUNE_PROVIDER", "chat_completions")
        .env("RUNE_BASE_URL", provider.base_url())
        .env("RUNE_MODEL", "scripted")
        .env("RUNE_API_KEY_ENV", "RUNE_FIXTURE_KEY")
        .env("RUNE_FIXTURE_KEY", "fixture-key")
        .current_dir(dir)
        .args(["--permission-mode", "ask", "--allow-unsandboxed"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("rune");
    let mut input = child.stdin.take().expect("stdin");
    // The second line is the script's next prompt; it must not be taken as an
    // answer to the approval the first prompt needs.
    writeln!(input, "write the file\ny\n/exit").expect("prompts");
    drop(input);
    let output = child.wait_with_output().expect("output");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert!(!dir.join("ran.txt").exists(), "the command ran: {stdout}");
    let requests = provider.requests();
    assert!(
        requests[1].body.contains("no way to ask for approval"),
        "{}",
        requests[1].body
    );
    // `y` reached the model as a prompt of its own.
    assert_eq!(requests.len(), 3, "{stdout}");
    assert!(requests[2].body.contains("\"y\""), "{}", requests[2].body);
}

/// Runs `rune` against a scripted chat completions provider in `dir`.
fn run_scripted(dir: &std::path::Path, base_url: &str, args: &[&str]) -> Output {
    let output = Command::new(binary())
        .isolated_env()
        .env("HOME", dir.join("home"))
        .env("RUNE_HOME", dir.join("state"))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("RUNE_PROVIDER", "chat_completions")
        .env("RUNE_BASE_URL", base_url)
        .env("RUNE_MODEL", "scripted")
        .env("RUNE_API_KEY_ENV", "RUNE_FIXTURE_KEY")
        .env("RUNE_FIXTURE_KEY", "fixture-key")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run binary");
    Output {
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

#[test]
fn doctor_provider_reports_every_check() {
    use rune_testkit::scripted::{ScriptedProvider, Turn};

    let dir = tempfile::tempdir().expect("tempdir");
    let provider = ScriptedProvider::start(vec![
        Turn::call("call_1", "current_directory", "{}"),
        Turn::text("workspace"),
    ]);
    let out = run_scripted(
        dir.path(),
        &provider.base_url(),
        &["doctor", "--provider", "chat_completions"],
    );
    assert_eq!(out.status, Some(0), "{}\n{}", out.stdout, out.stderr);
    let lines: Vec<&str> = out.stdout.lines().collect();
    assert_eq!(
        lines.first().copied(),
        Some("sending 2 short requests to chat_completions (scripted); estimated cost unknown")
    );
    let expected = [
        format!(
            "provider   chat_completions (scripted) at {}",
            provider.base_url()
        ),
        "reachable          ok".to_owned(),
        "authenticated      ok".to_owned(),
        "tool call parsed   ok".to_owned(),
        "reasoning replay   not applicable (no reasoning)".to_owned(),
        "cache fields       seen".to_owned(),
        "cost               unknown".to_owned(),
    ];
    for line in &expected {
        assert!(
            lines.contains(&line.as_str()),
            "missing {line:?} in\n{}",
            out.stdout
        );
    }
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("usage reported     ok (input ")),
        "{}",
        out.stdout
    );
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("limits             context ")),
        "{}",
        out.stdout
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let second: serde_json::Value = serde_json::from_str(&requests[1].body).expect("body");
    let messages = second["messages"].as_array().expect("messages");
    let answer = messages.last().expect("tool answer");
    assert_eq!(answer["role"], "tool");
    let name = dir
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .expect("name");
    assert!(answer["content"].to_string().contains(name), "{answer}");
    assert_eq!(second["tools"].as_array().map(Vec::len), Some(1));
}

#[test]
fn doctor_provider_reports_a_refused_key() {
    use rune_testkit::scripted::{ScriptedProvider, Turn};

    let dir = tempfile::tempdir().expect("tempdir");
    let provider = ScriptedProvider::start(vec![Turn::http_error(
        401,
        r#"{"error":{"message":"invalid api key"}}"#,
    )]);
    let out = run_scripted(
        dir.path(),
        &provider.base_url(),
        &["doctor", "--provider", "chat_completions", "--json"],
    );
    assert_eq!(out.status, Some(1), "{}\n{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("sending 2 short requests"),
        "{}",
        out.stderr
    );
    let value: serde_json::Value = serde_json::from_str(&out.stdout).expect("json");
    assert_eq!(value["provider"], "chat_completions");
    assert_eq!(value["model"], "scripted");
    assert_eq!(value["endpoint"], provider.base_url());
    assert!(value["cost_usd"].is_null());
    let checks = value["checks"].as_array().expect("checks");
    let status = |name: &str| {
        checks
            .iter()
            .find(|check| check["name"] == name)
            .map(|check| check["status"].as_str().unwrap_or_default().to_owned())
            .unwrap_or_default()
    };
    assert_eq!(status("reachable"), "ok");
    assert_eq!(status("authenticated"), "failed");
    assert_eq!(status("tool call parsed"), "not_applicable");
    assert_eq!(status("usage reported"), "not_applicable");
    assert_eq!(provider.request_count(), 1);
}

#[test]
fn doctor_without_provider_sends_nothing() {
    use rune_testkit::scripted::ScriptedProvider;

    let dir = tempfile::tempdir().expect("tempdir");
    let provider = ScriptedProvider::start(Vec::new());
    let out = run_scripted(dir.path(), &provider.base_url(), &["doctor"]);
    assert!(!out.stdout.contains("sending"), "{}", out.stdout);
    assert!(out.stdout.contains("provider"), "{}", out.stdout);
    assert_eq!(provider.request_count(), 0);
}

#[test]
fn doctor_provider_offline_refuses_a_public_endpoint() {
    let dir = tempfile::tempdir().expect("tempdir");
    let out = run_scripted(
        dir.path(),
        "https://api.example.com/v1",
        &["--offline", "doctor", "--provider", "chat_completions"],
    );
    assert_eq!(out.status, Some(1), "{}\n{}", out.stdout, out.stderr);
    assert!(
        out.stdout
            .contains("reachable          failed: outbound requests are disabled"),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout.contains("authenticated      not applicable"),
        "{}",
        out.stdout
    );
}

/// The key never reaches a trace file: not in the request headers, and not in
/// a tool result that printed it.
#[test]
fn traces_redact_the_key() {
    use rune_testkit::scripted::{ScriptedProvider, Turn};

    let key = "sk-trace-credential-0123456789";
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().canonicalize().expect("canonical root");
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::write(workspace.join("key.txt"), format!("{key}\n")).expect("key.txt");
    let provider = ScriptedProvider::start(vec![
        Turn::call("c1", "read_file", r#"{"path":"key.txt"}"#),
        Turn::text("done"),
    ]);
    let trace = root.join("trace");
    let output = Command::new(binary())
        .isolated_env()
        .env("HOME", root.join("home"))
        .env("RUNE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("xdg-state"))
        .env("RUNE_PROVIDER", "chat_completions")
        .env("RUNE_BASE_URL", provider.base_url())
        .env("RUNE_MODEL", "scripted")
        .env("RUNE_API_KEY_ENV", "RUNE_TRACE_TEST_KEY")
        .env("RUNE_TRACE_TEST_KEY", key)
        .current_dir(&workspace)
        .arg("--trace")
        .arg(&trace)
        .args(["ask", "Read key.txt."])
        .output()
        .expect("ask");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut files = 0;
    for entry in std::fs::read_dir(&trace).expect("trace directory") {
        let text = std::fs::read_to_string(entry.expect("entry").path()).expect("trace file");
        assert!(!text.contains(key), "{text}");
        files += 1;
    }
    assert_eq!(files, 4);
    assert!(
        provider.requests()[1]
            .body
            .contains("[redacted credential]")
    );
}

/// Runs `rune agents` in a workspace with profiles and roles of every kind.
fn agents(args: &[&str]) -> Output {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let workspace = dir.path().join("work");
    let project = workspace.join(".rune").join("agents");
    std::fs::create_dir_all(&project).expect("project agents");
    let user = dir.path().join("config").join("rune").join("agents");
    std::fs::create_dir_all(&user).expect("user agents");
    std::fs::write(
        project.join("reviewer.md"),
        "---\ndescription: Reviews changes\ntools: read_file\n---\nReview only.\n",
    )
    .expect("profile");
    std::fs::write(
        project.join("reviewer.json"),
        r#"{"instructions":"Old role.","tools":["read_file"]}"#,
    )
    .expect("shadowed role");
    std::fs::write(
        project.join("scout.json"),
        r#"{"instructions":"Scout.","tools":["read_file"]}"#,
    )
    .expect("role");
    std::fs::write(
        project.join("yolo.md"),
        "---\ndescription: Everything\npermission_mode: full-access\n---\n",
    )
    .expect("refused profile");
    std::fs::write(
        user.join("fast.md"),
        "---\ndescription: Quick answers\nmodel: small\n---\n",
    )
    .expect("user profile");
    let output = Command::new(binary())
        .arg("agents")
        .args(args)
        .current_dir(&workspace)
        .env("RUNE_RELEASES_API", support::NO_RELEASE_LOOKUP)
        .env("RUNE_HOME", dir.path().join("state"))
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("XDG_DATA_HOME", dir.path().join("data"))
        .output()
        .expect("run binary");
    Output {
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

#[test]
fn agents_lists_profiles_and_roles_with_their_sources() {
    let out = agents(&["--json"]);
    assert_eq!(out.status, Some(0), "{}", out.stderr);
    let listing: serde_json::Value = serde_json::from_str(&out.stdout).expect("JSON");
    let rows = listing["agents"].as_array().expect("agents");
    let summary: Vec<(&str, &str, &str)> = rows
        .iter()
        .map(|row| {
            (
                row["name"].as_str().expect("name"),
                row["kind"].as_str().expect("kind"),
                row["origin"].as_str().expect("origin"),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            ("fast", "profile", "user"),
            ("reviewer", "profile", "project"),
            ("reviewer", "role", "project"),
            ("scout", "role", "project"),
        ]
    );
    assert!(
        rows[1]["source"]
            .as_str()
            .is_some_and(|source| source.ends_with("reviewer.md")),
        "{rows:?}"
    );
    assert!(
        rows[2]["shadowed_by"]
            .as_str()
            .is_some_and(|source| source.ends_with("reviewer.md")),
        "{rows:?}"
    );
    let diagnostics = listing["diagnostics"].to_string();
    assert!(diagnostics.contains("full-access"), "{diagnostics}");
    assert!(diagnostics.contains("is used instead of"), "{diagnostics}");

    let out = agents(&[]);
    assert_eq!(out.status, Some(0), "{}", out.stderr);
    assert!(out.stdout.contains("Reviews changes"), "{}", out.stdout);
    assert!(out.stdout.contains("Quick answers"), "{}", out.stdout);
    assert!(out.stdout.contains("scout"), "{}", out.stdout);
    assert!(out.stdout.contains("warning: "), "{}", out.stdout);
}

/// Runs `rune` in a folder of its own, which is also its profile.
fn alone(dir: &std::path::Path, args: &[&str]) -> Output {
    let output = Command::new(binary())
        .isolated_env()
        .args(args)
        .env("HOME", dir)
        .env("RUNE_HOME", dir.join("state"))
        .env("RUNE_CONFIG", dir.join("config.toml"))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("OPENAI_API_KEY", "fixture-key")
        .current_dir(dir)
        .output()
        .expect("run binary");
    Output {
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

#[test]
fn words_and_values_a_command_cannot_use_are_refused() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    // The settings are written there, and only into a folder of the user's own.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
            .expect("private");
    }
    for (args, said) in [
        (&["limits", "set"][..], "`set`"),
        (&["sessions", "frob"], "`frob`"),
        (&["sessions", "--limit", "1000"], "from 1 to 100"),
        (&["sessions", "--limit", "0"], "from 1 to 100"),
        (&["config", "set", "theme", "zzz"], "zzz"),
    ] {
        let refused = alone(dir.path(), args);
        assert_ne!(refused.status, Some(0), "{args:?}: {}", refused.stdout);
        assert!(
            refused.stderr.contains(said),
            "{args:?}: {}",
            refused.stderr
        );
    }
    assert!(!dir.path().join("config.toml").exists());
    for args in [
        &["limits"][..],
        &["sessions"],
        &["sessions", "--limit", "100"],
        &["config", "set", "theme", "dusk"],
    ] {
        let done = alone(dir.path(), args);
        assert_eq!(done.status, Some(0), "{args:?}: {}", done.stderr);
    }
}

#[test]
fn auto_mode_is_said_to_run_what_it_runs_without_a_review() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    for action in ["skill:tidy", "subagent:run"] {
        let args = ["permissions", "--explain", action];
        let shown = alone(dir.path(), &args);
        assert!(
            shown.stdout.contains("in auto mode it runs without asking"),
            "{}",
            shown.stdout
        );
        let json = alone(dir.path(), &[&args[..], &["--json"]].concat());
        let json: serde_json::Value = serde_json::from_str(&json.stdout).expect("JSON");
        assert_eq!(json["auto"]["settled"], "runs", "{json}");
    }
    // Someone who wrote a rule to be asked is asked.
    let rule = "[[permission.rules]]\ntool = 'subagent'\nmatch = '*'\ndecision = 'ask'\n";
    std::fs::write(dir.path().join(".rune.toml"), rule).expect("project file");
    let asks = alone(dir.path(), &["permissions", "--explain", "subagent:run"]);
    assert!(asks.stdout.contains("asks first"), "{}", asks.stdout);
    // The file is named as a person writes its path.
    assert!(asks.stdout.contains(".rune.toml"), "{}", asks.stdout);
    assert!(!asks.stdout.contains("\\\\?\\"), "{}", asks.stdout);
}

#[test]
fn a_provider_named_for_one_run_comes_with_its_own_model() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let shown = alone(dir.path(), &["--provider", "openai", "auth", "--json"]);
    let shown: serde_json::Value = serde_json::from_str(&shown.stdout).expect("JSON");
    let preset = rune_net::providers::lookup("openai").and_then(|entry| entry.default_model);
    assert!(preset.is_some());
    assert_eq!(shown["model"].as_str(), preset, "{shown}");
    // Named by a variable it is the same.
    let output = Command::new(env!("CARGO_BIN_EXE_rune"))
        .isolated_env()
        .env("HOME", dir.path())
        .env("RUNE_HOME", dir.path().join("state"))
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("RUNE_PROVIDER", "openai")
        .args(["auth", "--json"])
        .output()
        .expect("rune");
    let shown: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON");
    assert_eq!(shown["model"].as_str(), preset, "{shown}");
}

#[cfg(windows)]
#[test]
fn the_sandbox_is_not_said_to_be_missing_from_windows() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let shown = alone(dir.path(), &["sandbox", "explain"]);
    assert!(
        !shown.stdout.contains("no supported sandbox"),
        "{}",
        shown.stdout
    );
}

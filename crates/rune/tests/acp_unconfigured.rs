//! An editor can start `rune acp` before any provider is connected.

#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::io::Write as _;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

#[test]
fn an_unconfigured_server_offers_a_terminal_login_and_refuses_sessions() {
    let root = tempfile::tempdir().expect("tempdir");
    let mut child = Command::new(env!("CARGO_BIN_EXE_rune"))
        .isolated_env()
        .env("HOME", root.path())
        .env("RUNE_HOME", root.path().join("state"))
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .current_dir(root.path())
        .arg("acp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("rune acp");
    // The handshake an agent list sends when it checks that an agent offers a
    // login, then a session request.
    let requests = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": 1,
            "clientInfo": {"name": "checker", "version": "1.0.0"},
            "clientCapabilities": {
                "terminal": true,
                "fs": {"readTextFile": true, "writeTextFile": true},
                "_meta": {"terminal_output": true, "terminal-auth": true},
            },
        }}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "session/new",
               "params": {"cwd": root.path().to_string_lossy(), "mcpServers": []}}),
    ];
    {
        let mut input = child.stdin.take().expect("stdin");
        for request in &requests {
            writeln!(input, "{request}").expect("write");
        }
    }
    let output = child.wait_with_output().expect("exit");
    assert!(output.status.success(), "{output:?}");
    let replies: Vec<Value> = String::from_utf8(output.stdout)
        .expect("utf-8")
        .lines()
        .map(|line| serde_json::from_str(line).expect("JSON"))
        .collect();
    assert_eq!(replies.len(), 2, "{replies:?}");
    let methods = &replies[0]["result"]["authMethods"];
    assert_eq!(methods[0]["type"], "terminal", "{replies:?}");
    assert_eq!(methods[0]["args"], json!(["--login"]));
    assert_eq!(replies[1]["error"]["code"], -32000, "{replies:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("answering until a provider is connected"),
        "{stderr}"
    );
}

#[test]
fn the_login_flag_is_accepted() {
    let out = Command::new(env!("CARGO_BIN_EXE_rune"))
        .isolated_env()
        .args(["acp", "--help"])
        .output()
        .expect("help");
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("--login"), "{text}");
}

//! What a run makes of the MCP servers a user declared: what they print, what
//! their tools answer, and how long a slow one is waited for.

#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::{Value, json};

/// A server offering `echo`, `fail` and `draw`. With a second argument it does
/// not answer `initialize` until that file exists. It greets on the stream the
/// protocol uses, as many servers do.
const SERVER: &str = r#"
import json, os, sys, time
print("fixture server listening", flush=True)
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    method = request["method"]
    if method == "initialize":
        while len(sys.argv) > 1 and not os.path.exists(sys.argv[1]):
            time.sleep(0.02)
        result = {"protocolVersion": request["params"]["protocolVersion"], "capabilities": {"tools": {}}}
    elif method == "tools/list":
        schema = {"type": "object", "properties": {}}
        result = {"tools": [{"name": name, "description": "Fixture " + name, "inputSchema": schema}
                            for name in ("echo", "fail", "draw")]}
    elif request["params"]["name"] == "fail":
        result = {"content": [{"type": "text", "text": "disk full"}], "isError": True}
    elif request["params"]["name"] == "draw":
        result = {"content": [{"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo="}]}
    else:
        result = {"content": [{"type": "text", "text": "the echo"}]}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
"#;

struct Home {
    root: tempfile::TempDir,
}

impl Home {
    /// A home whose user configuration declares the fixture as `local`.
    fn new(arguments: &[&Path]) -> Self {
        let home = Self {
            root: tempfile::tempdir().expect("temporary directory"),
        };
        let script = home.path("server.py");
        std::fs::write(&script, SERVER).expect("server");
        let mut args = vec![script];
        args.extend(arguments.iter().map(|path| path.to_path_buf()));
        // JSON strings are TOML strings too, whatever separators the paths have.
        let declared = format!(
            "[mcp_servers.local]\ncommand = {}\nargs = {}\n",
            json!(support::python()),
            json!(args)
        );
        std::fs::write(home.path("config.toml"), declared).expect("configuration");
        std::fs::create_dir(home.path("state")).expect("state");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let private = std::fs::Permissions::from_mode(0o700);
            std::fs::set_permissions(home.path("state"), private).expect("private state");
        }
        home
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn command(&self) -> Command {
        let root = self.root.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_rune"));
        command
            .isolated_env()
            .with_external_programs()
            .env("HOME", root)
            .env("RUNE_HOME", root.join("state"))
            .env("RUNE_CONFIG", root.join("config.toml"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .current_dir(root);
        // Without it Windows takes seconds to end each server.
        if let Some(drive) = std::env::var_os("SystemDrive") {
            command.env("SystemDrive", drive);
        }
        command
    }

    /// Calls a tool from the shell, which keeps the server's listing, so the
    /// next run knows the tools however slow this machine is.
    fn list_tools(&self) {
        let output = self
            .command()
            .args(["mcp", "call", "local", "echo"])
            .output()
            .expect("run rune");
        assert!(output.status.success(), "{output:?}");
    }

    /// Runs `rune ask` against the provider. `groq` speaks the scripted
    /// provider's dialect and is one the model catalog describes.
    fn ask(&self, provider: &ScriptedProvider) -> Output {
        self.command()
            .env("RUNE_PROVIDER", "groq")
            .env("RUNE_BASE_URL", provider.base_url())
            .env("RUNE_MODEL", "fixture-model")
            .env("RUNE_API_KEY_ENV", "RUNE_MCP_TEST_KEY")
            .env("RUNE_MCP_TEST_KEY", "fixture-key")
            .env("RUNE_MODELS_DEV_URL", "http://127.0.0.1:9/none")
            .args(["--permission-mode", "full-access", "ask", "use the server"])
            .output()
            .expect("run rune")
    }
}

fn bodies(provider: &ScriptedProvider) -> Vec<Value> {
    provider
        .requests()
        .iter()
        .map(|request| serde_json::from_str(&request.body).expect("request body"))
        .collect()
}

fn offered(body: &Value) -> Vec<&str> {
    body["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect()
}

/// The newest tool result a request carries.
fn last_result(body: &Value) -> String {
    body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .rfind(|message| message["role"] == "tool")
        .expect("a result")["content"]
        .to_string()
}

/// Runs `ask` with a server that comes up only after the first request was
/// sent. A run that waited for the server first would give up on it.
fn ask_with_the_gate_opened_by_the_first_request(
    home: &Home,
    gate: &Path,
    provider: &ScriptedProvider,
) -> Output {
    std::thread::scope(|scope| {
        let run = scope.spawn(|| home.ask(provider));
        while provider.request_count() == 0 && !run.is_finished() {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::fs::write(gate, "").expect("open the gate");
        run.join().expect("run")
    })
}

#[test]
fn a_slow_server_does_not_hold_the_first_request_and_its_tools_join() {
    let outside = tempfile::tempdir().expect("temporary directory");
    let gate = outside.path().join("gate");
    let home = Home::new(&[&gate]);

    // Never seen before, so its tools are not known when the first request
    // goes out. They are found by search, which waits for the server.
    let provider = ScriptedProvider::start(vec![
        Turn::call("find", "capability_search", r#"{"query":"echo"}"#),
        Turn::call(
            "use",
            "mcp_call",
            r#"{"server":"local","tool":"echo","arguments":{}}"#,
        ),
        Turn::text("done"),
    ]);
    let output = ask_with_the_gate_opened_by_the_first_request(&home, &gate, &provider);
    assert!(output.status.success(), "{output:?}");
    let requests = bodies(&provider);
    assert_eq!(requests.len(), 3, "{output:?}");
    assert!(offered(&requests[0]).contains(&"mcp_call"));
    assert!(!offered(&requests[0]).contains(&"mcp_local_echo"));
    assert!(last_result(&requests[1]).contains("local/echo"));
    assert!(last_result(&requests[2]).contains("the echo"));
    assert_eq!(requests[0]["tools"], requests[2]["tools"]);
    assert!(provider.prefix_rewrites().is_empty());

    // Its listing was kept, so the next run offers the tools by name before
    // the server is up, and the call waits for it.
    std::fs::remove_file(&gate).expect("close the gate");
    let provider = ScriptedProvider::start(vec![
        Turn::call("use", "mcp_local_echo", "{}"),
        Turn::text("done"),
    ]);
    let output = ask_with_the_gate_opened_by_the_first_request(&home, &gate, &provider);
    assert!(output.status.success(), "{output:?}");
    let requests = bodies(&provider);
    assert_eq!(requests.len(), 2, "{output:?}");
    assert!(offered(&requests[0]).contains(&"mcp_local_echo"));
    assert!(last_result(&requests[1]).contains("the echo"));
    assert_eq!(requests[0]["tools"], requests[1]["tools"]);
}

#[test]
fn a_failed_tool_is_said_to_have_failed() {
    let home = Home::new(&[]);
    home.list_tools();
    let provider = ScriptedProvider::start(vec![
        Turn::call("use", "mcp_local_fail", "{}"),
        Turn::text("done"),
    ]);
    let output = home.ask(&provider);
    let requests = bodies(&provider);
    assert_eq!(requests.len(), 2, "{output:?}");
    let result = last_result(&requests[1]);
    assert!(
        result.contains("the tool reported an error") && result.contains("disk full"),
        "{result}"
    );
}

#[test]
fn an_image_reaches_a_model_that_can_see_it_and_is_named_to_one_that_cannot() {
    let home = Home::new(&[]);
    home.list_tools();
    for sees in [true, false] {
        let input = if sees {
            json!(["text", "image"])
        } else {
            json!(["text"])
        };
        let catalog = json!({"groq": {"models": {"fixture-model": {
            "limit": {"context": 128_000, "output": 8_000}, "modalities": {"input": input},
        }}}});
        rune_core::paths::write_private(
            camino::Utf8Path::from_path(&home.path("state/models-dev.json")).expect("utf8"),
            &catalog.to_string(),
        )
        .expect("catalog");
        let provider = ScriptedProvider::start(vec![
            Turn::call("use", "mcp_local_draw", "{}"),
            Turn::text("done"),
        ]);
        let output = home.ask(&provider);
        let requests = provider.requests();
        assert_eq!(requests.len(), 2, "{output:?}");
        assert_eq!(
            requests[1]
                .body
                .contains("data:image/png;base64,iVBORw0KGgo"),
            sees,
            "{}",
            requests[1].body
        );
        let result = last_result(&bodies(&provider)[1]);
        let note = if sees { "attached" } else { "left out" };
        assert!(result.contains(note), "{result}");
    }
}

#[test]
fn a_check_shows_what_the_server_printed_beside_the_protocol() {
    let home = Home::new(&[]);
    let output = home
        .command()
        .args(["mcp", "check", "local"])
        .output()
        .expect("run rune");
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    assert!(said.contains("fixture server listening"), "{said}");
}

//! R-163: real interactive CLI, local model, and trusted stdio MCP fixtures.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::indexing_slicing)]

mod support;

/// Runs one selection of the Python fixture against the built binary.
fn run_fixture(selection: &str) {
    let output = std::process::Command::new("python3")
        .args([
            "-c",
            &support::python_script(include_str!("mcp_stdio.py")),
            env!("CARGO_BIN_EXE_rune"),
            selection,
        ])
        .output()
        .expect("python3 is required for the interactive MCP fixture");
    assert!(
        output.status.success(),
        "stdio MCP regression failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn interactive_stdio_mcp_obeys_trust_policy_and_lifecycle_bounds() {
    run_fixture("interactive");
}

#[test]
fn a_large_server_is_deferred_behind_mcp_call() {
    run_fixture("large");
}

#[test]
fn ask_connects_trusted_mcp_servers() {
    run_fixture("ask");
}

/// A stdio server offering `search` and `delete`.
const USER_SERVER: &str = r#"
import json, sys
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    method = request["method"]
    if method == "initialize":
        result = {"protocolVersion": request["params"]["protocolVersion"], "capabilities": {"tools": {}}}
    elif method == "tools/list":
        schema = {"type": "object", "properties": {}}
        result = {"tools": [{"name": "search", "description": "Find", "inputSchema": schema},
                            {"name": "delete", "description": "Remove", "inputSchema": schema}]}
    elif request["params"]["name"] == "delete":
        result = {"content": [{"type": "text", "text": "refused"}], "isError": True}
    else:
        arguments = json.dumps(request["params"].get("arguments"), sort_keys=True)
        result = {"content": [{"type": "text", "text": "found " + arguments}]}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
"#;

/// A workspace with no trust record, a user file, and isolated roots.
struct UserWorkspace {
    dir: tempfile::TempDir,
}

impl UserWorkspace {
    fn new(user_file: &str) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("server.py"), USER_SERVER).expect("write server");
        let script = dir.path().join("server.py");
        let text = user_file.replace("{script}", &script.to_string_lossy());
        std::fs::write(dir.path().join("user.toml"), text).expect("write user file");
        std::fs::create_dir(dir.path().join("repo")).expect("repo");
        Self { dir }
    }

    fn project(&self, document: &serde_json::Value) {
        std::fs::write(self.dir.path().join("repo/.mcp.json"), document.to_string())
            .expect("write project file");
    }

    fn run(&self, args: &[&str]) -> serde_json::Value {
        let output = self.output(args);
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).expect("JSON report")
    }

    fn output(&self, args: &[&str]) -> std::process::Output {
        use support::CommandExt as _;
        std::process::Command::new(env!("CARGO_BIN_EXE_rune"))
            .args(args)
            .current_dir(self.dir.path().join("repo"))
            .isolated_env()
            .with_external_programs()
            .env("RUNE_HOME", self.dir.path().join("state"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("config"))
            .env("XDG_DATA_HOME", self.dir.path().join("data"))
            .env("RUNE_CONFIG", self.dir.path().join("user.toml"))
            .output()
            .expect("run rune")
    }
}

/// The exit status, standard output and standard error of one run.
fn outcome(output: &std::process::Output) -> (i32, String, String) {
    (
        output.status.code().expect("exit status"),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

const LOCAL_SERVER: &str = "[mcp_servers.local]\ncommand = \"python3\"\nargs = [\"{script}\"]\n";

#[test]
fn mcp_call_prints_the_tool_text() {
    let workspace = UserWorkspace::new(LOCAL_SERVER);
    let (code, stdout, stderr) =
        outcome(&workspace.output(&["mcp", "call", "local", "search", r#"{"q":"rune"}"#]));
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout, "found {\"q\": \"rune\"}\n");
    // The arguments default to an empty object.
    let (code, stdout, stderr) = outcome(&workspace.output(&["mcp", "call", "local", "search"]));
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout, "found {}\n");
}

/// A server of the protocol revision without a handshake, which writes down the
/// method of each request.
const STATELESS_SERVER: &str = r#"
import json, sys
revision = "2026-07-28"
for line in sys.stdin:
    request = json.loads(line)
    method, params = request["method"], request.get("params", {})
    with open(sys.argv[1], "a") as log:
        log.write(method + "
")
    reply = {"jsonrpc": "2.0", "id": request["id"]}
    if params.get("_meta", {}).get("io.modelcontextprotocol/protocolVersion") != revision:
        reply["error"] = {"code": -32022, "message": "that revision is not spoken here",
                          "data": {"supported": [revision]}}
    elif method == "tools/list":
        reply["result"] = {"resultType": "complete", "ttlMs": 0, "cacheScope": "public", "tools": [
            {"name": "search", "description": "Find", "inputSchema": {"type": "object"}}]}
    else:
        reply["result"] = {"resultType": "complete", "content": [{"type": "text", "text": "found"}]}
    print(json.dumps(reply), flush=True)
"#;

#[test]
fn a_server_without_a_handshake_is_offered_one_in_the_first_run_only() {
    let workspace = UserWorkspace::new(
        "[mcp_servers.local]
command = \"python3\"
args = [\"{script}\", \"{script}.log\"]
",
    );
    let script = workspace.dir.path().join("server.py");
    std::fs::write(&script, STATELESS_SERVER).expect("write server");
    for received in [
        &["initialize", "tools/list", "tools/call"][..],
        &["tools/list", "tools/call"],
    ] {
        let (code, stdout, stderr) =
            outcome(&workspace.output(&["mcp", "call", "local", "search"]));
        assert_eq!(
            (code, stdout.as_str()),
            (
                0, "found
"
            ),
            "{stderr}"
        );
        let log = workspace.dir.path().join("server.py.log");
        let text = std::fs::read_to_string(&log).expect("log");
        assert_eq!(text.lines().collect::<Vec<_>>(), received);
        std::fs::remove_file(log).expect("log");
    }
    let report = workspace.run(&["mcp", "check", "local", "--json"]);
    assert_eq!(
        report["servers"][0]["check"]["protocol_version"], "2026-07-28",
        "{report}"
    );
}

#[test]
fn mcp_call_json_is_the_result_object() {
    let workspace = UserWorkspace::new(LOCAL_SERVER);
    let report = workspace.run(&["mcp", "call", "local", "search", "--json"]);
    assert_eq!(
        report,
        serde_json::json!({
            "content": [{"type": "text", "text": "found {}"}],
            "isError": false
        })
    );
}

#[test]
fn mcp_call_exits_1_when_the_tool_reports_an_error() {
    let workspace = UserWorkspace::new(LOCAL_SERVER);
    let (code, stdout, _) = outcome(&workspace.output(&["mcp", "call", "local", "delete"]));
    assert_eq!((code, stdout.as_str()), (1, "refused\n"));
    let output = workspace.output(&["mcp", "call", "local", "delete", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON result");
    assert_eq!(
        report,
        serde_json::json!({
            "content": [{"type": "text", "text": "refused"}],
            "isError": true
        })
    );
}

#[test]
fn mcp_call_names_an_unknown_tool_and_lists_the_offered_ones() {
    let workspace = UserWorkspace::new(LOCAL_SERVER);
    let (code, stdout, stderr) = outcome(&workspace.output(&["mcp", "call", "local", "missing"]));
    assert_eq!(code, 1, "{stderr}");
    assert!(stdout.is_empty(), "{stdout}");
    assert!(
        stderr.contains("MCP server local has no tool `missing`"),
        "{stderr}"
    );
    assert!(
        stderr.contains("hint: local offers: search, delete"),
        "{stderr}"
    );
    // A tool the allow list hides is not offered either.
    let workspace = UserWorkspace::new(&format!("{LOCAL_SERVER}tools = [\"search\"]\n"));
    let (code, _, stderr) = outcome(&workspace.output(&["mcp", "call", "local", "delete"]));
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("hint: local offers: search\n"), "{stderr}");
}

#[test]
fn mcp_call_names_an_unknown_server() {
    let workspace = UserWorkspace::new(LOCAL_SERVER);
    let (code, _, stderr) = outcome(&workspace.output(&["mcp", "call", "nope", "search"]));
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("no MCP server named `nope`"), "{stderr}");
    assert!(
        stderr.contains("hint: list the configured servers with rune mcp list"),
        "{stderr}"
    );
}

#[test]
fn mcp_call_refuses_an_unapproved_project_server() {
    let workspace = UserWorkspace::new("");
    let script = workspace.dir.path().join("server.py");
    workspace.project(&serde_json::json!({
        "mcpServers": {"project": {"command": "python3", "args": [script]}}
    }));
    let (code, _, stderr) = outcome(&workspace.output(&["mcp", "call", "project", "search"]));
    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains("MCP server project in .mcp.json is not approved"),
        "{stderr}"
    );
    assert!(stderr.contains("rune projects approve"), "{stderr}");
    // Once approved, the same call runs.
    let approve = workspace.output(&["projects", "approve"]);
    assert!(approve.status.success(), "{approve:?}");
    let (code, stdout, stderr) = outcome(&workspace.output(&["mcp", "call", "project", "search"]));
    assert_eq!((code, stdout.as_str()), (0, "found {}\n"), "{stderr}");
    // Reordering the definition keeps the approval.
    workspace.project(&serde_json::json!({
        "mcpServers": {"project": {"args": [script], "command": "python3"}}
    }));
    let (code, _, stderr) = outcome(&workspace.output(&["mcp", "call", "project", "search"]));
    assert_eq!(code, 0, "{stderr}");
    // Changing what it runs does not: the approval named the old definition.
    workspace.project(&serde_json::json!({
        "mcpServers": {"project": {"command": "python3", "args": [script, "--other"]}}
    }));
    let (code, _, stderr) = outcome(&workspace.output(&["mcp", "call", "project", "search"]));
    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains("MCP server project in .mcp.json changed since it was approved"),
        "{stderr}"
    );
}

#[test]
fn mcp_call_arguments_that_are_not_one_json_object_are_a_usage_error() {
    let workspace = UserWorkspace::new(LOCAL_SERVER);
    for (args, message) in [
        (
            &["mcp", "call", "local", "search", "{not json"][..],
            "not valid JSON",
        ),
        (
            &["mcp", "call", "local", "search", "[1]"][..],
            "must be a JSON object",
        ),
        (&["mcp", "call", "local"][..], "expected `rune mcp call"),
        (
            &["mcp", "call", "local", "search", "{}", "extra"][..],
            "expected `rune mcp call",
        ),
    ] {
        let (code, stdout, stderr) = outcome(&workspace.output(args));
        assert_eq!(code, 2, "{args:?}: {stderr}");
        assert!(stdout.is_empty(), "{args:?}: {stdout}");
        assert!(stderr.contains(message), "{args:?}: {stderr}");
    }
}

#[test]
fn a_user_server_connects_without_trust() {
    let workspace =
        UserWorkspace::new("[mcp_servers.local]\ncommand = \"python3\"\nargs = [\"{script}\"]\n");
    let report = workspace.run(&["mcp", "list", "--json"]);
    let servers = report["servers"].as_array().expect("servers");
    assert_eq!(servers.len(), 1, "{report}");
    assert_eq!(servers[0]["name"], "local");
    assert_eq!(servers[0]["source"], "user");
    assert_eq!(servers[0]["status"], "connected", "{report}");
}

#[test]
fn doctor_lists_a_user_mcp_server() {
    use support::CommandExt as _;
    let workspace =
        UserWorkspace::new("[mcp_servers.local]\ncommand = \"python3\"\nargs = [\"{script}\"]\n");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_rune"))
        .args(["doctor", "--json", "--offline"])
        .current_dir(workspace.dir.path().join("repo"))
        .isolated_env()
        .with_external_programs()
        .env("RUNE_HOME", workspace.dir.path().join("state"))
        .env("XDG_CONFIG_HOME", workspace.dir.path().join("config"))
        .env("XDG_DATA_HOME", workspace.dir.path().join("data"))
        .env("RUNE_CONFIG", workspace.dir.path().join("user.toml"))
        .output()
        .expect("run rune");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON report");
    let mcp = report["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|check| check["name"] == "mcp")
        .expect("mcp check");
    assert_eq!(mcp["outcome"], "ok", "{report}");
    assert!(
        mcp["detail"]
            .as_str()
            .is_some_and(|detail| detail.starts_with("1 servers connected, ")),
        "{report}"
    );
}

#[test]
fn user_servers_win_name_clashes() {
    let workspace =
        UserWorkspace::new("[mcp_servers.github]\ncommand = \"python3\"\nargs = [\"{script}\"]\n");
    workspace.project(&serde_json::json!({
        "mcpServers": {
            "github": {"command": "/bin/false"},
            "other": {"command": "/bin/false"}
        }
    }));
    let report = workspace.run(&["mcp", "list", "--json"]);
    let servers = report["servers"].as_array().expect("servers");
    let names: Vec<_> = servers
        .iter()
        .map(|server| (server["name"].clone(), server["source"].clone()))
        .collect();
    assert_eq!(
        names,
        [
            (serde_json::json!("github"), serde_json::json!("user")),
            (serde_json::json!("other"), serde_json::json!("project")),
        ],
        "{report}"
    );
    assert_eq!(servers[0]["status"], "connected", "{report}");
    // The project server is still held to its trust gate.
    assert_eq!(servers[1]["status"], "blocked", "{report}");
    assert_eq!(
        report["warnings"],
        serde_json::json!([
            "MCP server github in .mcp.json has the same name as a user server and was skipped"
        ])
    );
}

#[test]
fn the_tool_allow_list_filters_tools() {
    let workspace = UserWorkspace::new(
        "[mcp_servers.local]\ncommand = \"python3\"\nargs = [\"{script}\"]\n\
         tools = [\"search\", \"missing\"]\n",
    );
    let report = workspace.run(&["mcp", "check", "--json"]);
    let check = &report["servers"][0]["check"];
    let tools: Vec<_> = check["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .map(|tool| tool["server_tool"].as_str().expect("name").to_owned())
        .collect();
    assert_eq!(tools, ["search"], "{report}");
    assert!(
        check["warnings"]
            .as_array()
            .expect("warnings")
            .contains(&serde_json::json!("MCP server local has no tool missing")),
        "{report}"
    );
}

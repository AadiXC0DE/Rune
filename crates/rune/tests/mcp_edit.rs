//! `rune mcp add` and `rune mcp remove` change the user configuration by the
//! lines of one server and nothing else.

#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::path::Path;
use std::process::{Command, Output};

use rune_testkit::routes::{Asked, Reply, RouteServer};
use serde_json::{Value, json};

/// A file with a layout and comments worth keeping.
const BEFORE: &str = "# my settings\nmodel_catalog = false   # no downloads\n\n[mcp_servers.first]\n# keep this one\ncommand = \"first-server\"\n\n[limits]\nmax_agent_steps = 9\n";

/// In a folder of its own, which Rune keeps private.
fn file(root: &Path) -> std::path::PathBuf {
    root.join("settings").join("config.toml")
}

fn mcp(root: &Path, args: &[&str]) -> Output {
    mcp_with(root, args, &[])
}

/// Runs `rune mcp` with these variables set.
fn mcp_with(root: &Path, args: &[&str], variables: &[(&str, &str)]) -> Output {
    rune(root, &[&["mcp"], args].concat(), variables)
}

fn rune(root: &Path, args: &[&str], variables: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rune"))
        .isolated_env()
        .env("HOME", root)
        .env("RUNE_HOME", root.join("state"))
        .env("RUNE_CONFIG", file(root))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .envs(variables.iter().copied())
        .current_dir(root)
        .args(args)
        .output()
        .expect("run rune")
}

fn text(root: &Path) -> String {
    std::fs::read_to_string(file(root)).expect("configuration")
}

fn home() -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("temporary directory");
    let file = file(root.path());
    let file = camino::Utf8Path::from_path(&file).expect("utf8");
    rune_core::paths::create_dir_private(file.parent().expect("a folder")).expect("settings");
    rune_core::paths::write_private(file, BEFORE).expect("configuration");
    root
}

#[test]
fn adding_and_removing_a_server_leaves_every_other_line_alone() {
    let root = home();
    let output = mcp(
        root.path(),
        &[
            "add",
            "files",
            "--env",
            "TOKEN",
            "--env",
            "MODE=fast",
            "--",
            "npx",
            "-y",
            "file-server",
        ],
    );
    assert!(output.status.success(), "{output:?}");
    let after = text(root.path());
    assert!(after.starts_with(BEFORE), "{after}");
    let parsed: toml::Table = toml::from_str(&after).expect("TOML");
    let server = &parsed["mcp_servers"]["files"];
    assert_eq!(server["command"].as_str(), Some("npx"));
    assert_eq!(server["args"].as_array().expect("args").len(), 2);
    // The value of a variable named alone stays where it is.
    assert_eq!(server["env"]["TOKEN"].as_str(), Some("${TOKEN}"));
    assert_eq!(server["env"]["MODE"].as_str(), Some("fast"));

    // A name that is taken is refused and nothing changes.
    let output = mcp(root.path(), &["add", "files", "https://mcp.example/"]);
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(text(root.path()), after);

    let output = mcp(root.path(), &["remove", "files"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(text(root.path()).trim_end(), BEFORE.trim_end());

    let output = mcp(root.path(), &["remove", "first"]);
    assert!(output.status.success(), "{output:?}");
    let left = text(root.path());
    assert!(
        left.contains("# no downloads") && !left.contains("first-server"),
        "{left}"
    );
    assert!(left.contains("[limits]\nmax_agent_steps = 9"), "{left}");
}

#[test]
fn a_server_at_an_address_is_added_to_a_home_without_a_configuration() {
    let root = tempfile::tempdir().expect("temporary directory");
    let output = mcp(
        root.path(),
        &[
            "add",
            "docs",
            "https://mcp.example/v1",
            "--header",
            "X-Team: ${TEAM}",
        ],
    );
    assert!(output.status.success(), "{output:?}");
    let parsed: toml::Table = toml::from_str(&text(root.path())).expect("TOML");
    let server = &parsed["mcp_servers"]["docs"];
    assert_eq!(server["url"].as_str(), Some("https://mcp.example/v1"));
    assert_eq!(server["headers"]["X-Team"].as_str(), Some("${TEAM}"));
}

#[test]
fn a_projects_server_is_not_removed_and_still_needs_trust() {
    let root = home();
    let project = "{\"mcpServers\": {\"shared\": {\"command\": \"shared-server\"}}}\n";
    std::fs::write(root.path().join(".mcp.json"), project).expect("project file");
    let output = mcp(root.path(), &["remove", "shared"]);
    assert!(!output.status.success(), "{output:?}");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains(".mcp.json"), "{said}");
    assert_eq!(text(root.path()), BEFORE);
    assert_eq!(
        std::fs::read_to_string(root.path().join(".mcp.json")).expect("project file"),
        project
    );
    // Adding a server of one's own approves nothing the project asks for.
    assert!(
        mcp(root.path(), &["add", "mine", "https://mcp.example/"])
            .status
            .success()
    );
    let listed = mcp(root.path(), &["list", "--offline"]);
    let listed = String::from_utf8_lossy(&listed.stdout);
    assert!(
        listed.contains("shared  project  stdio  pending"),
        "{listed}"
    );
}

#[test]
fn a_command_with_flags_is_told_about_the_separator() {
    let root = home();
    let output = mcp(root.path(), &["add", "files", "npx", "-y", "file-server"]);
    assert!(!output.status.success(), "{output:?}");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(
        said.contains("put `--` before a server's command"),
        "{said}"
    );
    assert_eq!(text(root.path()), BEFORE);
}

/// The token no output may hold.
const SECRET: &str = "s3cret-token-value";

/// An MCP server that takes nobody without the token.
fn guarded() -> RouteServer {
    RouteServer::start(|asked: &Asked| {
        if asked.header("authorization") != Some(&format!("Bearer {SECRET}")) {
            return Reply::error(401, &json!({"error": "no token"}));
        }
        let call = asked.json();
        let result = match call["method"].as_str() {
            Some("initialize") => json!({
                "protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                "serverInfo": {"name": "guarded", "version": "1"},
            }),
            Some("tools/list") => json!({"tools": [
                {"name": "look", "description": "Looks.", "inputSchema": {"type": "object"}},
            ]}),
            _ => json!({}),
        };
        Reply::json(&json!({"jsonrpc": "2.0", "id": call["id"], "result": result}))
    })
}

/// What was printed, both streams, which never holds the token.
fn shown(output: &Output) -> String {
    let shown = [&output.stdout, &output.stderr]
        .map(|text| String::from_utf8_lossy(text).into_owned())
        .concat();
    assert!(!shown.contains(SECRET), "{shown}");
    shown
}

#[test]
fn a_server_that_wants_a_token_takes_it_from_a_variable() {
    let server = guarded();
    let root = home();
    let address = format!("{}/mcp", server.address());
    let header = "Authorization: Bearer ${GUARD_TOKEN}";
    let added = mcp(root.path(), &["add", "guard", &address, "--header", header]);
    assert!(added.status.success(), "{added:?}");

    let token = [("GUARD_TOKEN", SECRET)];
    let checked = mcp_with(root.path(), &["check", "guard", "--json"], &token);
    let report: Value = serde_json::from_str(&shown(&checked)).expect("JSON");
    assert_eq!(report["servers"][0]["status"], "connected", "{report}");
    assert!(!text(root.path()).contains(SECRET));

    // Without the variable the reason names it, and nothing is sent.
    let asked = server.asked().len();
    let unset = shown(&mcp(root.path(), &["check", "guard"]));
    assert!(
        unset.contains("`GUARD_TOKEN` is not set and the declaration gives no default"),
        "{unset}"
    );
    assert_eq!(server.asked().len(), asked);

    // A token that is refused is not a login that is missing.
    let wrong = [("GUARD_TOKEN", "old")];
    let refused = shown(&mcp_with(root.path(), &["call", "guard", "look"], &wrong));
    assert!(refused.contains("rejected the credential"), "{refused}");
    assert!(!refused.contains("mcp login"), "{refused}");
}

#[test]
fn a_project_s_server_gets_the_token_only_once_it_is_approved() {
    let server = guarded();
    let root = home();
    std::fs::write(
        root.path().join(".mcp.json"),
        json!({"mcpServers": {"guard": {
            "type": "http",
            "url": format!("{}/mcp", server.address()),
            "headers": {"authorization": "Bearer ${GUARD_TOKEN}"},
        }}})
        .to_string(),
    )
    .expect("project file");
    let token = [("GUARD_TOKEN", SECRET)];
    let status = || {
        let checked = mcp_with(root.path(), &["check", "guard", "--json"], &token);
        let report: Value = serde_json::from_str(&shown(&checked)).expect("JSON");
        report["servers"][0]["status"].clone()
    };
    assert_eq!(status(), "blocked");
    assert!(server.asked().is_empty());
    let approved = rune(root.path(), &["projects", "approve"], &[]);
    assert!(approved.status.success(), "{approved:?}");
    assert_eq!(status(), "connected");
}

#[test]
fn a_token_that_is_written_out_is_refused_and_not_saved() {
    let root = home();
    let header = format!("Authorization: Bearer {SECRET}");
    let refused = mcp(
        root.path(),
        &["add", "guard", "https://mcp.example/", "--header", &header],
    );
    assert!(!refused.status.success(), "{refused:?}");
    assert!(shown(&refused).contains("Bearer ${TOKEN}"), "{refused:?}");
    assert_eq!(text(root.path()), BEFORE);
}

#[test]
fn a_declaration_that_is_refused_says_what_is_wrong_with_it() {
    let root = home();
    let cases = [
        (
            json!({"url": "http://127.0.0.1:1/", "headers": {"Authorization": SECRET}}),
            "an `Authorization` header takes its value from a variable",
        ),
        (
            json!({"command": "server", "arguments": ["a"]}),
            "carries unsupported key `arguments`",
        ),
        (
            json!({"type": "http", "command": "server"}),
            "a server of type http takes no `command`",
        ),
        (
            json!({"type": "pipe", "command": "server"}),
            "`type` is neither stdio nor http",
        ),
        (
            json!({"command": "server", "enabled": "yes"}),
            "`enabled` is not true or false",
        ),
        (
            json!({"url": "ftp://files.example/"}),
            "needs an http:// or https:// URL",
        ),
    ];
    for (declared, reason) in cases {
        std::fs::write(
            root.path().join(".mcp.json"),
            json!({"mcpServers": {"odd": declared}}).to_string(),
        )
        .expect("project file");
        let approved = rune(root.path(), &["projects", "approve"], &[]);
        assert!(approved.status.success(), "{approved:?}");
        let said = shown(&mcp(root.path(), &["check", "odd"]));
        assert!(said.contains(reason), "{reason}: {said}");
        assert!(!said.contains("\\\\?\\"), "{said}");
    }
}

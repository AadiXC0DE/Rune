//! `rune mcp add` and `rune mcp remove` change the user configuration by the
//! lines of one server and nothing else.

#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::path::Path;
use std::process::{Command, Output};

/// A file with a layout and comments worth keeping.
const BEFORE: &str = "# my settings\nmodel_catalog = false   # no downloads\n\n[mcp_servers.first]\n# keep this one\ncommand = \"first-server\"\n\n[limits]\nmax_agent_steps = 9\n";

/// In a folder of its own, which Rune keeps private.
fn file(root: &Path) -> std::path::PathBuf {
    root.join("settings").join("config.toml")
}

fn mcp(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rune"))
        .isolated_env()
        .env("HOME", root)
        .env("RUNE_HOME", root.join("state"))
        .env("RUNE_CONFIG", file(root))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .current_dir(root)
        .arg("mcp")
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

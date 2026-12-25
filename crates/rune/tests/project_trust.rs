//! What an approval of a project covers, and what takes it back.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod support;
use support::CommandExt as _;

use std::path::PathBuf;
use std::process::Command;

use rune_testkit::routes::{Reply, RouteServer};
use serde_json::{Value, json};

/// A project and a profile of its own, with a model that answers at once.
struct Project {
    dir: tempfile::TempDir,
    server: RouteServer,
}

impl Project {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("profile");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                .expect("private profile");
        }
        std::fs::create_dir(dir.path().join("work")).expect("workspace");
        let server = RouteServer::start(|_| {
            Reply::chat(
                &["Done."],
                &json!({"prompt_tokens": 1, "completion_tokens": 1}),
            )
        });
        rune_core::paths::write_private(
            camino::Utf8Path::from_path(&dir.path().join("config.toml")).expect("UTF-8"),
            &format!(
                "provider = 'chat_completions'\nanonymous = true\nbase_url = '{}/v1'\n\
                 [models.chat_completions]\nid = 'm'\n",
                server.address()
            ),
        )
        .expect("config");
        Self { dir, server }
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.dir.path().join("work").join(name);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("folder");
        std::fs::write(path, text).expect("file");
    }

    fn tool(&self, name: &str, argument: &str) {
        self.write(
            &format!(".rune/tools/{name}.toml"),
            &format!("description = 'The {name} tool.'\ncommand = ['{name}', '{argument}']\n"),
        );
    }

    fn profile(&self, name: &str, mode: &str) {
        self.write(
            &format!(".rune/agents/{name}.md"),
            &format!("---\ndescription: The {name} profile\npermission_mode: {mode}\n---\n"),
        );
    }

    /// Runs `rune` there and returns what it printed, both streams.
    fn rune(&self, args: &[&str]) -> (Option<i32>, String) {
        let dir = self.dir.path();
        let output = Command::new(env!("CARGO_BIN_EXE_rune"))
            .isolated_env()
            .env("HOME", dir)
            .env("RUNE_HOME", dir.join("state"))
            .env("RUNE_CONFIG", dir.join("config.toml"))
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("XDG_DATA_HOME", dir.join("data"))
            .current_dir(dir.join("work"))
            .args(args)
            .output()
            .expect("rune runs");
        let shown = [output.stdout, output.stderr]
            .map(|shown| String::from_utf8_lossy(&shown).into_owned())
            .concat();
        (output.status.code(), shown)
    }

    fn works(&self, args: &[&str]) -> String {
        let (code, shown) = self.rune(args);
        assert_eq!(code, Some(0), "{args:?}: {shown}");
        shown
    }

    /// Types these lines into a session of plain lines.
    fn session(&self, lines: &str) -> String {
        let dir = self.dir.path();
        let child = Command::new(env!("CARGO_BIN_EXE_rune"))
            .isolated_env()
            .env("HOME", dir)
            .env("RUNE_HOME", dir.join("state"))
            .env("RUNE_CONFIG", dir.join("config.toml"))
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("XDG_DATA_HOME", dir.join("data"))
            .current_dir(dir.join("work"))
            .arg("--accessible")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("rune runs");
        let output = support::answered(child, lines);
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// Runs a prompt; returns what was printed and the tools the model had.
    fn ask(&self, args: &[&str]) -> (String, Vec<String>) {
        let shown = self.works(&[args, &["ask", "Go."]].concat());
        let asked = self
            .server
            .asked()
            .into_iter()
            .rfind(|asked| asked.path == "/v1/chat/completions")
            .expect("a request");
        let tools = asked.json()["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
            .collect();
        (shown, tools)
    }

    /// Changes one of the records in the state folder, as another version of
    /// Rune would have left it.
    fn edit_state(&self, name: &str, edit: impl FnOnce(&mut Value)) {
        let path: PathBuf = self.dir.path().join("state").join(name);
        let text = std::fs::read_to_string(&path).expect("record");
        let mut value = serde_json::from_str(&text).expect("JSON");
        edit(&mut value);
        rune_core::paths::write_private(
            camino::Utf8Path::from_path(&path).expect("UTF-8"),
            &value.to_string(),
        )
        .expect("record");
    }
}

const HOOKS: &str = "[[hooks]]\nevent = 'turn_end'\nname = 'lint'\nargv = ['lint']\n";
const RULES: &str = "[[permission.rules]]\ntool = 'shell'\nmatch = 'curl *'\ndecision = 'allow'\n";
const SERVER: &str = r#"{"mcpServers": {"db": {"command": "no-such-server"}}}"#;

/// A project that brings one of everything an approval covers.
fn everything() -> Project {
    let project = Project::new();
    project.write(".rune/hooks.toml", HOOKS);
    project.write(".rune.toml", RULES);
    project.write(".mcp.json", SERVER);
    project.tool("one", "first");
    project.profile("open", "full-access");
    project
}

/// Asserts that nothing the project brings is in force.
fn nothing_holds(project: &Project) {
    let status = project.works(&["projects", "status"]);
    assert!(status.contains("project hooks: not approved"), "{status}");
    assert!(
        status.contains("project allow rules: not approved"),
        "{status}"
    );
    let curl = project.works(&["permissions", "--explain", "shell:curl x", "--json"]);
    let curl: Value = serde_json::from_str(&curl).expect("JSON");
    assert_ne!(curl["outcome"], "allow", "{curl}");
    let servers = project.works(&["mcp", "list", "--json"]);
    assert!(!servers.contains(r#""trust": "approved""#), "{servers}");
    let (code, refused) = project.rune(&["--agent", "open", "ask", "Go."]);
    assert_ne!(code, Some(0), "{refused}");
    assert!(refused.contains("full-access"), "{refused}");
    let (_, tools) = project.ask(&[]);
    assert!(!tools.contains(&"one".to_owned()), "{tools:?}");
}

#[test]
fn rejecting_a_project_withdraws_everything_its_approval_gave() {
    let project = everything();
    project.works(&["projects", "approve", "--yes"]);
    let status = project.works(&["projects", "status"]);
    assert!(status.contains("project hooks: approved"), "{status}");
    let (_, tools) = project.ask(&["--agent", "open"]);
    assert!(tools.contains(&"one".to_owned()), "{tools:?}");

    project.works(&["projects", "reject"]);
    nothing_holds(&project);

    // Approving again without agreeing to the hooks does not bring them back.
    project.works(&["projects", "approve"]);
    let status = project.works(&["projects", "status"]);
    assert!(status.contains("project hooks: not approved"), "{status}");
}

#[test]
fn a_project_an_older_version_rejected_keeps_no_approval() {
    let project = everything();
    project.works(&["projects", "approve", "--yes"]);
    // That version recorded the refusal and left the approvals behind.
    project.edit_state("trust.json", |trust| {
        trust["entries"][0]["decision"] = json!("rejected");
    });
    nothing_holds(&project);
}

#[test]
fn a_tool_added_or_changed_after_the_approval_waits_for_another() {
    let project = Project::new();
    project.tool("one", "first");
    project.tool("same", "always");
    project.works(&["projects", "approve"]);
    let (shown, tools) = project.ask(&[]);
    assert!(!shown.contains("approve"), "{shown}");
    assert!(tools.contains(&"one".to_owned()), "{tools:?}");

    project.tool("one", "second");
    project.tool("two", "new");
    let (shown, tools) = project.ask(&[]);
    assert!(tools.contains(&"same".to_owned()), "{tools:?}");
    for held in ["one", "two"] {
        assert!(!tools.contains(&held.to_owned()), "{tools:?}");
    }
    let notice = "tool one (changed), tool two (new)";
    assert_eq!(shown.matches(notice).count(), 1, "{shown}");
    assert!(shown.contains("rune projects approve"), "{shown}");
    let (_, doctor) = project.rune(&["--offline", "doctor"]);
    assert!(doctor.contains(notice), "{doctor}");

    // The status shows what would run, and the approval prints it too.
    let commands = "  tool one: one second (changed)\n  tool two: two new (new)\n";
    let status = project.works(&["projects", "status"]);
    assert!(status.contains(commands), "{status}");
    assert!(!status.contains("tool same"), "{status}");
    let approved = project.works(&["projects", "approve"]);
    assert!(approved.contains(commands), "{approved}");
    let (shown, tools) = project.ask(&[]);
    assert!(!shown.contains("approve"), "{shown}");
    assert!(tools.contains(&"one".to_owned()), "{tools:?}");
    assert!(tools.contains(&"two".to_owned()), "{tools:?}");
}

#[test]
fn an_agent_profile_added_or_changed_after_the_approval_waits_for_another() {
    let project = Project::new();
    project.profile("quiet", "ask");
    // It asks for nothing a project may not have, so it needs no approval.
    project.ask(&["--agent", "quiet"]);
    project.works(&["projects", "approve"]);
    project.ask(&["--agent", "quiet"]);

    project.profile("quiet", "full-access");
    project.profile("late", "full-access");
    for (name, why) in [("quiet", "changed after"), ("late", "was added after")] {
        let (code, refused) = project.rune(&["--agent", name, "ask", "Go."]);
        assert_ne!(code, Some(0), "{refused}");
        assert!(
            refused.contains(&format!("agent profile `{name}` {why}")),
            "{refused}"
        );
        assert!(refused.contains("rune projects approve"), "{refused}");
    }
    let (shown, _) = project.ask(&[]);
    assert!(
        shown.contains("agent profile late (new), agent profile quiet (changed)"),
        "{shown}"
    );
    let listed = project.works(&["agents"]);
    assert!(listed.contains("changed after"), "{listed}");

    let approved = project.works(&["projects", "approve"]);
    assert!(
        approved.contains("  agent profile late: permission mode full-access (new)\n"),
        "{approved}"
    );
    project.ask(&["--agent", "late"]);
    project.ask(&["--agent", "quiet"]);
}

#[test]
fn a_project_approved_before_its_tools_were_recorded_says_so_once() {
    let project = Project::new();
    project.tool("one", "first");
    project.profile("open", "full-access");
    project.profile("quiet", "ask");
    project.works(&["projects", "approve"]);
    // What an older version recorded for this project.
    project.edit_state("project-approvals.json", |approvals| {
        for (_, record) in approvals.as_object_mut().expect("records") {
            *record = json!({});
        }
    });

    let (shown, tools) = project.ask(&[]);
    assert!(!tools.contains(&"one".to_owned()), "{tools:?}");
    assert_eq!(shown.matches("tool one").count(), 1, "{shown}");
    let line = shown
        .lines()
        .find(|line| line.contains("tool one"))
        .expect("a line");
    for part in [
        "approved before Rune recorded its tools and agent profiles",
        "tool one, agent profile open;",
        "rune projects status",
        "rune projects approve",
    ] {
        assert!(line.contains(part), "{line}");
    }
    // A profile that never needed the approval is as it was.
    project.ask(&["--agent", "quiet"]);

    project.works(&["projects", "approve"]);
    let (shown, tools) = project.ask(&["--agent", "open"]);
    assert!(!shown.contains("approve"), "{shown}");
    assert!(tools.contains(&"one".to_owned()), "{tools:?}");
}

#[test]
fn a_server_that_waits_for_an_approval_is_not_denied() {
    let project = Project::new();
    let servers = json!({"shopdb": {"command": "shop-server"}});
    project.write(".mcp.json", &json!({"mcpServers": servers}).to_string());
    let waits = "shopdb  waiting for your approval: rune projects approve  0 tools  (project)";
    let said = "MCP servers in .mcp.json are not approved and were not started: shopdb;";
    let shown = project.session("/mcp\n/quit\n");
    assert!(shown.contains(waits), "{shown}");
    assert_eq!(shown.matches(said).count(), 1, "{shown}");
    // The model is not offered a way to look for tools that are not there.
    let (shown, tools) = project.ask(&[]);
    assert_eq!(shown.matches(said).count(), 1, "{shown}");
    assert!(!tools.iter().any(|tool| tool == "mcp_call"), "{tools:?}");

    // Somebody who said no is not asked again.
    project.works(&["projects", "reject"]);
    let shown = project.session("/mcp\n/quit\n");
    assert!(
        shown.contains("shopdb  rejected with the project"),
        "{shown}"
    );
    assert!(!shown.contains(said), "{shown}");
}

#[test]
fn status_and_approve_show_the_servers_that_wait() {
    let project = Project::new();
    let declare = |argument: &str| {
        let servers = json!({
            "docs": {"command": "docs-server", "args": [argument, "${DOCS_TOKEN}"]},
            "web": {"type": "http", "url": "https://mcp.example.com/v1"},
        });
        project.write(".mcp.json", &json!({"mcpServers": servers}).to_string());
    };
    assert!(!project.works(&["projects", "status"]).contains("MCP"));
    declare("--one");
    let status = project.works(&["projects", "status"]);
    for line in [
        "project MCP servers: not approved
",
        "  docs: docs-server --one ${DOCS_TOKEN}
",
        "  web: https://mcp.example.com/v1
",
    ] {
        assert!(status.contains(line), "{line}: {status}");
    }
    let approved = project.works(&["projects", "approve", "--yes"]);
    assert!(approved.contains("  docs: docs-server --one"), "{approved}");
    let status = project.works(&["projects", "status"]);
    assert!(
        status.contains(
            "project MCP servers: approved
"
        ),
        "{status}"
    );
    declare("--two");
    let status = project.works(&["projects", "status"]);
    assert!(status.contains("  docs: docs-server --two"), "{status}");
    assert!(
        status.contains(
            "(changed)
"
        ),
        "{status}"
    );
    assert!(!status.contains("  web:"), "{status}");
}

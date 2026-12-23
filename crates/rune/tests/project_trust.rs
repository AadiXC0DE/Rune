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

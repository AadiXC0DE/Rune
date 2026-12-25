//! Sandbox explanation through the real command-line surface.
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        for relative in [
            "workspace/.git/hooks",
            "saved/.git/hooks",
            "added",
            "home/.ssh",
            "config",
            "state",
        ] {
            std::fs::create_dir_all(dir.path().join(relative)).expect("fixture directory");
        }
        for relative in ["workspace/.git/config", "saved/.git/config"] {
            std::fs::write(dir.path().join(relative), "[core]\n").expect("config fixture");
        }
        // TOML serialization preserves platform path separators.
        let config = toml::to_string(&serde_json::json!({
            "additional_directories": [dir.path().join("saved").to_str().expect("utf8")],
            "permission_mode": "full-access",
        }))
        .expect("toml");
        std::fs::write(dir.path().join("config.toml"), config).expect("config");
        Self { dir }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rune"))
            .current_dir(self.dir.path().join("workspace"))
            .isolated_env()
            .env("HOME", self.dir.path().join("home"))
            .env("RUNE_HOME", self.dir.path().join("state"))
            .env("RUNE_CONFIG", self.dir.path().join("config.toml"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("config"))
            .env("XDG_DATA_HOME", self.dir.path().join("data"))
            .env("PATH", self.dir.path().join("missing-bin"))
            .args(args)
            .output()
            .expect("rune")
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stderr.is_empty());
        serde_json::from_slice(&output.stdout).expect("json report")
    }
}

/// Where a path leads, as a person writes it.
fn resolved(path: &Path) -> String {
    let real = path.canonicalize().expect("resolved");
    rune_core::paths::display_path(real.to_str().expect("utf8"))
}

#[test]
fn fixture_command_reports_paths_and_sources_without_executing() {
    let fixture = Fixture::new();
    let added = fixture.dir.path().join("added");
    let command = "echo executed > SHOULD_NOT_EXIST";
    let report = fixture.json(&[
        "sandbox",
        "explain",
        "--json",
        "--add-dir",
        added.to_str().expect("utf8"),
        "--",
        command,
    ]);
    assert_eq!(report["command"], command);
    assert!(
        !fixture
            .dir
            .path()
            .join("workspace/SHOULD_NOT_EXIST")
            .exists()
    );
    assert!(
        !report["backend"]["value"]
            .as_str()
            .expect("backend")
            .is_empty()
    );
    assert!(
        report["backend"]["source"]
            .as_str()
            .expect("source")
            .contains("probe")
    );
    let roots = report["writable_roots"].as_array().expect("roots");
    assert_eq!(roots.len(), 3);
    assert_eq!(
        roots[0]["path"],
        resolved(&fixture.dir.path().join("workspace"))
    );
    assert_eq!(
        roots[1]["path"],
        resolved(&fixture.dir.path().join("saved"))
    );
    assert_eq!(roots[1]["source"], "user additional_directories");
    assert_eq!(roots[2]["path"], resolved(&added));
    assert_eq!(roots[2]["source"], "command_line --add-dir");
    let protected = report["protected_paths"].as_array().expect("protections");
    for relative in [
        "workspace/.git/config",
        "workspace/.git/hooks",
        "saved/.git/config",
        "saved/.git/hooks",
        "home/.ssh",
        "state",
    ] {
        assert!(
            protected.iter().any(|rule| rule["path"]
                == resolved(&fixture.dir.path().join(relative))
                && !rule["source"].as_str().expect("source").is_empty()),
            "missing {relative}: {report}"
        );
    }
    assert_eq!(report["network"]["value"], false);
    let text = fixture.run(&["sandbox", "explain", "--", command]);
    assert!(text.status.success());
    let text = String::from_utf8(text.stdout).expect("utf8");
    for label in [
        "backend:",
        "writable roots:",
        "network policy: denied",
        "protected paths:",
        "source:",
    ] {
        assert!(text.contains(label), "{text}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn absent_hooks_report_the_read_only_git_parent_without_creating_hooks() {
    let fixture = Fixture::new();
    let git = fixture.dir.path().join("workspace/.git");
    std::fs::remove_dir(git.join("hooks")).expect("remove hooks");
    let report = fixture.json(&["sandbox", "explain", "--json", "--", "echo fixture"]);
    let protected = report["protected_paths"].as_array().expect("protections");
    assert!(
        protected.iter().any(|rule| {
            rule["path"] == resolved(&git)
                && rule["access"] == "read_only"
                && rule["source"]
                    .as_str()
                    .expect("source")
                    .contains("Linux protects .git when hooks are absent")
        }),
        "{report}"
    );
    assert!(!git.join("hooks").exists(), "explanation created hooks");
}

#[test]
fn nested_repository_protections_are_reported_in_workspace_and_additional_roots() {
    let fixture = Fixture::new();
    for root in ["workspace/vendor/child", "saved/child"] {
        let repository = fixture.dir.path().join(root);
        std::fs::create_dir_all(repository.join(".git/hooks")).expect("nested hooks");
        std::fs::write(repository.join(".git/config"), "[core]\n").expect("nested config");
    }
    let report = fixture.json(&["sandbox", "explain", "--json", "--", "echo fixture"]);
    let protected = report["protected_paths"].as_array().expect("protections");
    for root in ["workspace/vendor/child", "saved/child"] {
        for relative in [".git/config", ".git/hooks"] {
            let path = resolved(&fixture.dir.path().join(root).join(relative));
            assert!(
                protected.iter().any(|rule| rule["path"] == path
                    && rule["access"] == "read_only"
                    && rule["source"]
                        .as_str()
                        .expect("source")
                        .contains("PROTECTED_REPOSITORY_PATHS")),
                "missing {path}: {report}"
            );
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn absent_macos_hooks_report_the_destination_without_creating_hooks() {
    let fixture = Fixture::new();
    for root in ["workspace", "saved"] {
        std::fs::remove_dir(fixture.dir.path().join(root).join(".git/hooks"))
            .expect("remove hooks");
    }
    let report = fixture.json(&["sandbox", "explain", "--json", "--", "echo fixture"]);
    let protected = report["protected_paths"].as_array().expect("protections");
    for root in ["workspace", "saved"] {
        let git = fixture.dir.path().join(root).join(".git");
        let hooks = format!("{}/hooks", resolved(&git));
        assert!(
            protected.iter().any(|rule| {
                rule["path"] == hooks
                    && rule["access"] == "read_only"
                    && rule["source"]
                        .as_str()
                        .expect("source")
                        .contains("macOS protects absent hooks destinations")
            }),
            "{report}"
        );
        assert!(!protected.iter().any(|rule| rule["path"] == resolved(&git)));
        assert!(!git.join("hooks").exists(), "explanation created hooks");
    }
}

#[test]
fn offline_overrides_an_explicit_context_grant_and_reports_its_source() {
    let fixture = Fixture::new();
    let granted = fixture.json(&[
        "sandbox",
        "explain",
        "--external-access",
        "--json",
        "--",
        "echo fixture",
    ]);
    assert_eq!(granted["network"]["value"], true);
    assert!(
        granted["network"]["source"]
            .as_str()
            .expect("source")
            .contains("command_line")
    );
    let offline = fixture.json(&[
        "--offline",
        "sandbox",
        "explain",
        "--external-access",
        "--json",
        "--",
        "echo fixture",
    ]);
    assert_eq!(offline["network"]["value"], false);
    assert_eq!(
        offline["network"]["source"],
        "command_line offline=true overrides external access"
    );
}

#[test]
fn sandbox_explain_reports_the_network_flag() {
    let fixture = Fixture::new();
    let granted = fixture.json(&["--network", "sandbox", "explain", "--json", "--", "curl x"]);
    assert_eq!(granted["network"]["value"], true, "{granted}");
    assert!(
        granted["network"]["source"]
            .as_str()
            .expect("source")
            .contains("shell_network=true"),
        "{granted}"
    );
    let denied = fixture.json(&["sandbox", "explain", "--json", "--", "curl x"]);
    assert_eq!(denied["network"]["value"], false, "{denied}");
    // --offline still wins over --network.
    let offline = fixture.json(&[
        "--offline",
        "--network",
        "sandbox",
        "explain",
        "--json",
        "--",
        "curl x",
    ]);
    assert_eq!(offline["network"]["value"], false, "{offline}");
    assert!(
        offline["network"]["source"]
            .as_str()
            .expect("source")
            .contains("offline=true"),
        "{offline}"
    );
}

#[test]
fn sandbox_explain_lists_cache_roots() {
    let fixture = Fixture::new();
    std::fs::create_dir_all(fixture.dir.path().join("home/.cache")).expect("cache");
    let report = fixture.json(&["sandbox", "explain", "--json", "--", "go build"]);
    let caches = report["cache_roots"].as_array().expect("cache roots");
    assert!(
        caches.iter().any(|cache| {
            cache["path"] == resolved(&fixture.dir.path().join("home/.cache"))
                && cache["source"] == "default ~/.cache"
        }),
        "{report}"
    );
    let text = fixture.run(&["sandbox", "explain", "--", "go build"]);
    let text = String::from_utf8(text.stdout).expect("utf8");
    assert!(text.contains("cache root: "), "{text}");
    assert!(text.contains("(source: default ~/.cache)"), "{text}");
    // A protected directory named in the configuration is refused.
    let config = fixture.dir.path().join("config.toml");
    let mut contents = std::fs::read_to_string(&config).expect("config");
    contents.push_str("sandbox_cache_roots = [\"~/.ssh\"]\n");
    std::fs::write(&config, contents).expect("config");
    let report = fixture.json(&["sandbox", "explain", "--json", "--", "go build"]);
    assert_eq!(report["cache_roots"], serde_json::json!([]), "{report}");
    assert_eq!(
        report["cache_roots_refused"],
        serde_json::json!([{"entry": "~/.ssh", "reason": "a protected directory"}]),
        "{report}"
    );
}

#[test]
fn saved_roots_can_be_ignored_while_command_line_roots_remain() {
    let fixture = Fixture::new();
    let added = fixture.dir.path().join("added");
    let report = fixture.json(&[
        "sandbox",
        "explain",
        "--json",
        "--no-additional-dirs",
        "--add-dir",
        added.to_str().expect("utf8"),
        "--",
        "echo fixture",
    ]);
    let roots = report["writable_roots"].as_array().expect("roots");
    assert_eq!(roots.len(), 2);
    assert_eq!(roots[1]["path"], resolved(&added));
    assert_eq!(roots[1]["source"], "command_line --add-dir");
}

#[test]
fn missing_command_invalid_action_and_missing_root_are_rejected() {
    let fixture = Fixture::new();
    for args in [
        vec!["sandbox", "run", "echo fixture"],
        vec![
            "sandbox",
            "explain",
            "--add-dir",
            "missing-root",
            "--",
            "echo fixture",
        ],
        vec!["sandbox", "explain", "--", "   "],
    ] {
        let output = fixture.run(&args);
        assert!(!output.status.success(), "{args:?}");
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
    }
}

#[test]
fn explain_without_a_command_prints_the_backend() {
    let fixture = Fixture::new();
    std::fs::create_dir_all(fixture.dir.path().join("home/.cache")).expect("cache");
    let output = fixture.run(&["sandbox", "explain"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).expect("utf8");
    assert!(
        !text.lines().any(|line| line.starts_with("command:")),
        "{text}"
    );
    for label in [
        "backend: ",
        "support: ",
        "allow_unsandboxed: ",
        "network policy: ",
        "cache root",
        "writable roots:",
        "protected paths:",
    ] {
        assert!(text.contains(label), "missing {label}: {text}");
    }
    let report = fixture.json(&["sandbox", "explain", "--json"]);
    assert!(report["command"].is_null(), "{report}");
    assert!(
        !report["backend"]["value"]
            .as_str()
            .expect("backend")
            .is_empty()
    );
    let guidance = report.get("guidance").expect("guidance key");
    if let Some(sentence) = guidance.as_str() {
        assert!(text.contains(&format!("guidance: {sentence}\n")), "{text}");
    } else {
        assert!(guidance.is_null(), "{report}");
        assert!(!text.contains("guidance:"), "{text}");
    }
    assert_eq!(text.contains("job object:"), cfg!(windows), "{text}");
}

#[cfg(target_os = "linux")]
#[test]
fn missing_backend_reports_refusal_or_explicit_unsandboxed_fallback() {
    let fixture = Fixture::new();
    let refused = fixture.json(&["sandbox", "explain", "--json", "--", "echo fixture"]);
    assert_eq!(refused["backend"]["value"], "namespaces");
    assert_eq!(refused["support"], "unsupported");
    assert_eq!(refused["enforcement"], "refused");
    assert_eq!(refused["effective_network"], "not_run");
    assert_eq!(refused["protections_applied"], false);
    let fallback = fixture.json(&[
        "sandbox",
        "explain",
        "--json",
        "--allow-unsandboxed",
        "--",
        "echo fixture",
    ]);
    assert_eq!(fallback["enforcement"], "unsandboxed");
    assert_eq!(fallback["effective_network"], "unrestricted");
    assert_eq!(fallback["protections_applied"], false);
    assert_eq!(
        fallback["allow_unsandboxed"]["source"],
        "command_line allow_unsandboxed"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_supported_backend_only_runs_its_probe_and_never_the_fixture_command() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let bin = fixture.dir.path().join("missing-bin");
    std::fs::create_dir(&bin).expect("bin");
    let helper = bin.join("bwrap");
    std::fs::write(
        &helper,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >> probe.log\nexit 0\n",
    )
    .expect("helper");
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).expect("executable");
    let report = fixture.json(&[
        "sandbox",
        "explain",
        "--json",
        "--",
        "echo executed > SHOULD_NOT_EXIST",
    ]);
    assert_eq!(report["enforcement"], "enforced");
    assert_eq!(report["protections_applied"], true);
    assert_eq!(report["effective_network"], "denied");
    assert_eq!(report["temporary_roots"][0]["path"], "/tmp");
    assert_eq!(report["writable_device_paths"][0]["path"], "/dev");
    let workspace = fixture.dir.path().join("workspace");
    assert!(!workspace.join("SHOULD_NOT_EXIST").exists());
    let probe = std::fs::read_to_string(workspace.join("probe.log")).expect("probe log");
    // Between the two it covers the service sockets this machine has.
    assert!(
        probe.starts_with("--ro-bind\n/\n/\n--proc\n/proc\n") && probe.ends_with("\n/bin/true\n"),
        "{probe}"
    );
    assert_eq!(probe.matches("/bin/true").count(), 1, "{probe}");
    assert!(!probe.contains("SHOULD_NOT_EXIST"), "{probe}");
}

#[cfg(unix)]
#[test]
fn a_root_alias_is_reported_where_the_backend_resolves_it() {
    let fixture = Fixture::new();
    let alias = fixture.dir.path().join("alias");
    let saved = fixture.dir.path().join("saved");
    std::os::unix::fs::symlink(&saved, &alias).expect("alias");
    let report = fixture.json(&[
        "sandbox",
        "explain",
        "--json",
        "--no-additional-dirs",
        "--add-dir",
        alias.to_str().expect("utf8"),
        "--",
        "echo fixture",
    ]);
    assert_eq!(report["writable_roots"][1]["path"], resolved(&saved));
    assert!(
        report["protected_paths"]
            .as_array()
            .expect("protections")
            .iter()
            .any(|rule| rule["path"] == resolved(&saved.join(".git/hooks")))
    );
}

#[test]
fn shorthand_matches_explicit_explain_in_text_and_json() {
    let fixture = Fixture::new();
    for flags in [
        vec![],
        vec!["--json"],
        vec!["--external-access"],
        vec!["--external-access", "--json"],
    ] {
        let mut explicit = vec!["sandbox", "explain"];
        explicit.extend_from_slice(&flags);
        explicit.extend(["--", "rm", "-rf", "/"]);
        let mut shorthand = vec!["sandbox"];
        shorthand.extend_from_slice(&flags);
        shorthand.extend(["--", "rm", "-rf", "/"]);
        let expected = fixture.run(&explicit);
        let actual = fixture.run(&shorthand);
        assert!(expected.status.success(), "{expected:?}");
        assert_eq!(actual.status.code(), expected.status.code());
        assert_eq!(actual.stdout, expected.stdout);
        assert_eq!(actual.stderr, expected.stderr);
    }
    let invalid = fixture.run(&["sandbox", "rm", "-rf", "/"]);
    assert!(!invalid.status.success());
    assert!(
        String::from_utf8(invalid.stderr)
            .expect("error")
            .contains("put `--` before the command")
    );
}

#[test]
fn top_level_help_names_sandbox_and_mcp_actions() {
    let fixture = Fixture::new();
    let output = fixture.run(&["help"]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).expect("help");
    let sandbox = text
        .lines()
        .find(|line| line.trim_start().starts_with("sandbox "))
        .expect("sandbox summary");
    assert!(
        sandbox.contains("sandbox [explain] [-- <command>]"),
        "{sandbox}"
    );
    let mcp = text
        .lines()
        .find(|line| line.trim_start().starts_with("mcp "))
        .expect("mcp summary");
    for action in ["mcp list", "mcp check", "mcp import"] {
        assert!(mcp.contains(action), "{mcp}");
    }
    let reference = fixture.run(&["reference"]);
    assert!(reference.status.success());
    let reference = String::from_utf8(reference.stdout).expect("reference");
    assert!(
        reference.contains("rune sandbox [explain] [--external-access] [--json] [-- <command>]")
    );
}

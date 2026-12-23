//! A mistake in a configuration file is said where a session starts, and never
//! turns a protection off.

#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::path::Path;
use std::process::{Command, Output};

/// Runs `rune` in a project whose file holds `text`, with no user settings.
fn rune(root: &Path, text: &str, arguments: &[&str]) -> Output {
    let project = root.join("project");
    std::fs::create_dir_all(&project).expect("project");
    std::fs::write(project.join(".rune.toml"), text).expect("project settings");
    Command::new(env!("CARGO_BIN_EXE_rune"))
        .isolated_env()
        .env("HOME", root)
        .env("RUNE_HOME", root.join("state"))
        .env("RUNE_CONFIG", root.join("absent.toml"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .current_dir(project)
        .args(arguments)
        .output()
        .expect("run rune")
}

const ONE_BAD_RULE: &str = "[[permission.rules]]\ntool = \"shell\"\nmatch = \"ls\"\n\
                            decision = \"deny\"\n\n[[permission.rules]]\ntool = \"shell\"\n\
                            match = \"date\"\ndecision = \"denny\"\n";

#[test]
fn a_misspelled_rule_leaves_a_deny_in_force() {
    let root = tempfile::tempdir().expect("temporary directory");
    let explain = |target: &str| {
        let output = rune(
            root.path(),
            ONE_BAD_RULE,
            &["permissions", "--explain", target],
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let listing = explain("shell:ls");
    assert!(listing.contains("refused"), "{listing}");
    let clock = explain("shell:date");
    assert!(!clock.contains("allowed"), "{clock}");
}

/// The usual way to make the folder is `mkdir`, which leaves it readable.
#[cfg(unix)]
#[test]
fn a_setting_is_saved_in_a_folder_made_by_hand() {
    use std::os::unix::fs::PermissionsExt as _;
    let root = tempfile::tempdir().expect("temporary directory");
    let folder = root.path().join("config/rune");
    std::fs::create_dir_all(&folder).expect("folder");
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let output = Command::new(env!("CARGO_BIN_EXE_rune"))
        .isolated_env()
        .env("HOME", root.path())
        .env("RUNE_HOME", root.path().join("state"))
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env_remove("RUNE_CONFIG")
        .current_dir(root.path())
        .args(["config", "set", "effort", "low"])
        .output()
        .expect("run rune");
    assert!(output.status.success(), "{output:?}");
    assert!(folder.join("config.toml").is_file());
    let mode = std::fs::metadata(&folder)
        .expect("folder")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
}

#[test]
fn a_run_says_which_setting_was_not_understood() {
    let root = tempfile::tempdir().expect("temporary directory");
    // No provider is configured, so the run stops after saying so.
    let output = rune(root.path(), ONE_BAD_RULE, &["ask", "hello"]);
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(errors.contains("permission rule 2"), "{errors}");
    assert!(errors.contains(".rune.toml"), "{errors}");

    let output = rune(
        root.path(),
        "[[permissions]]\ntool = \"shell\"\n",
        &["ask", "hello"],
    );
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(errors.contains("unknown key permissions"), "{errors}");

    // Commands that only report stay quiet; `doctor` lists the same findings.
    let output = rune(root.path(), ONE_BAD_RULE, &["limits"]);
    assert!(output.stderr.is_empty(), "{output:?}");
}

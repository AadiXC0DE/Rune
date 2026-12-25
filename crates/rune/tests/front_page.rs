//! The README, the site and the installers, held to the program built from the
//! same commit.

#![allow(clippy::expect_used, clippy::panic)]

mod support;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Asks the program about the pages under `root`.
fn ask_about(root: &Path) -> Output {
    Command::new(support::python())
        .arg(repository().join("scripts/front_page.py"))
        .arg(env!("CARGO_BIN_EXE_rune"))
        .arg("--root")
        .arg(root)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("python runs")
}

/// Copies what the script reads into a folder a test may change.
fn pages() -> tempfile::TempDir {
    let folder = tempfile::tempdir().expect("tempdir");
    let mut files = vec![
        "README.md".to_owned(),
        "CHANGELOG.md".to_owned(),
        "site/index.html".to_owned(),
        "examples/first-fix/README.md".to_owned(),
        "CONTRIBUTING.md".to_owned(),
        ".github/ISSUE_TEMPLATE/bug.yml".to_owned(),
        ".github/ISSUE_TEMPLATE/provider.yml".to_owned(),
        "site/docs/configuration.html".to_owned(),
        "packaging/github-action/README.md".to_owned(),
        "packaging/github-action/examples/review.yml".to_owned(),
        "packaging/github-action/examples/issue-to-pr.yml".to_owned(),
    ];
    for entry in std::fs::read_dir(repository().join("site/pages")).expect("pages") {
        let name = entry.expect("page").file_name();
        files.push(format!("site/pages/{}", name.to_string_lossy()));
    }
    for file in files {
        let target = folder.path().join(&file);
        std::fs::create_dir_all(target.parent().expect("parent")).expect("folder");
        std::fs::copy(repository().join(&file), target).expect("copy");
    }
    folder
}

fn change(root: &Path, file: &str, from: &str, to: &str) {
    let path = root.join(file);
    let text = std::fs::read_to_string(&path)
        .expect("read")
        .replace("\r\n", "\n");
    assert!(text.contains(from), "{file} has no {from}");
    std::fs::write(path, text.replacen(from, to, 1)).expect("write");
}

#[test]
fn the_program_knows_everything_the_pages_name() {
    let output = ask_about(&repository());
    assert!(
        output.status.success(),
        "the pages name what this program does not know:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_name_the_program_does_not_know_is_listed() {
    let folder = pages();
    let root = folder.path();
    change(
        root,
        "README.md",
        "```sh\nrune  ",
        "```sh\nrune frobnicate      # no such command\nrune connect nobody\n\
         rune ask --no-such-flag \"why?\"\nrune  ",
    );
    change(
        root,
        "README.md",
        "In a session:\n",
        "In a session `/nosuch`, `/undo --hard` and `no_such_key = true`:\n",
    );
    change(
        root,
        "site/docs/configuration.html",
        "<tr><td><code>model</code>",
        "<tr><td><code>no_such_setting</code></td></tr>\n<tr><td><code>model</code>",
    );
    change(
        root,
        "packaging/github-action/examples/review.yml",
        "model: ",
        "model: old-",
    );
    change(
        root,
        "packaging/github-action/examples/issue-to-pr.yml",
        "packaging/github-action@v",
        "packaging/github-action@main-",
    );
    let output = ask_about(root);
    let listed = String::from_utf8_lossy(&output.stdout).into_owned();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    for (page, objection) in [
        ("README.md", "`frobnicate` is not a command"),
        ("README.md", "`nobody` is not a provider"),
        ("README.md", "`--no-such-flag` is not a flag of `rune ask`"),
        ("README.md", "`/nosuch` is not a session command"),
        ("README.md", "`--hard` is not a flag of `/undo`"),
        ("README.md", "`no_such_key` is not a setting"),
        (
            "site/docs/configuration.html",
            "`no_such_setting`: is not a setting",
        ),
        ("examples/review.yml", "`model: old-"),
        ("examples/issue-to-pr.yml", "the newest release is v"),
    ] {
        assert!(
            listed
                .lines()
                .any(|line| line.contains(page) && line.contains(objection)),
            "{objection} is not listed:\n{listed}"
        );
    }
    assert_eq!(listed.lines().count(), 9, "{listed}");
}

/// Piped into `iex`, the installer runs in the window somebody goes on working in.
#[cfg(windows)]
#[test]
fn the_windows_installer_leaves_the_window_as_it_was() {
    let script = repository().join("scripts/install.ps1");
    let line = format!(
        "$ErrorActionPreference = 'Continue'; \
         try {{ Get-Content -Raw -LiteralPath '{}' | Invoke-Expression }} catch {{ \"$_\" }}; \
         \"preference $ErrorActionPreference\"; \"set $(Test-Path variable:Archive)\"",
        script.display()
    );
    let folder = tempfile::tempdir().expect("folder");
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &line])
        // Nothing listens there, so nothing is installed.
        .env("RUNE_INSTALL_BASE_URL", "http://127.0.0.1:9/releases")
        .env("RUNE_INSTALL_DIR", folder.path().join("bin"))
        .env("RUNE_VERSION", "0.0.1")
        .env("RUNE_NO_MODIFY_PATH", "1")
        .output()
        .expect("powershell");
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(said.contains("rune: could not download"), "{said}");
    assert!(said.contains("preference Continue"), "{said}");
    assert!(said.contains("set False"), "{said}");
}

/// The installers replace a file of this name only when they find this in it.
#[test]
fn the_installers_know_this_program() {
    const MARK: &str = "AadiXC0DE/Rune";
    for script in ["scripts/install.sh", "scripts/install.ps1"] {
        let text = std::fs::read_to_string(repository().join(script)).expect("script");
        assert!(text.contains(&format!("'{MARK}'")), "{script}");
    }
    let program = std::fs::read(env!("CARGO_BIN_EXE_rune")).expect("program");
    assert!(
        program
            .windows(MARK.len())
            .any(|part| part == MARK.as_bytes()),
        "the program does not hold {MARK}"
    );
}

//! `rune skills` adds skills from a git repository, lists them and removes them.

#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args([
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "user.name=test",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git runs");
    assert!(
        status.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&status.stderr)
    );
}

fn skill(dir: &Path, name: &str, description: &str) {
    std::fs::create_dir_all(dir).expect("skill dir");
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\nUse it well.\n"),
    )
    .expect("SKILL.md");
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    workspace: PathBuf,
    repository: PathBuf,
}

impl Fixture {
    /// A repository with two skills under `skills/`, and a `next` branch that
    /// changes one of them.
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("root");
        let workspace = root.join("work");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let repository = root.join("skills-repo");
        std::fs::create_dir_all(&repository).expect("repository");
        git(&repository, &["init", "--quiet", "--initial-branch=main"]);
        skill(
            &repository.join("skills/pdf-tools"),
            "pdf-tools",
            "Read PDFs",
        );
        std::fs::write(
            repository.join("skills/pdf-tools/helper.py"),
            "print('hi')\n",
        )
        .expect("helper");
        skill(
            &repository.join("skills/sql-review"),
            "sql-review",
            "Review SQL",
        );
        std::fs::write(repository.join("README.md"), "Two skills.\n").expect("readme");
        git(&repository, &["add", "-A"]);
        git(&repository, &["commit", "--quiet", "-m", "two skills"]);
        git(&repository, &["checkout", "--quiet", "-b", "next"]);
        skill(
            &repository.join("skills/pdf-tools"),
            "pdf-tools",
            "Read PDFs, next",
        );
        git(&repository, &["commit", "--quiet", "-am", "next"]);
        git(&repository, &["checkout", "--quiet", "main"]);
        Self {
            _dir: dir,
            root,
            workspace,
            repository,
        }
    }

    fn rune(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rune"))
            .isolated_env()
            .with_external_programs()
            .env("HOME", &self.root)
            .env("USERPROFILE", &self.root)
            .env("RUNE_HOME", self.root.join("state"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .current_dir(&self.workspace)
            .args(args)
            .output()
            .expect("rune runs")
    }

    fn user_skills(&self) -> PathBuf {
        self.root.join("config").join("rune").join("skills")
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn skills_are_added_from_a_repository_listed_and_removed() {
    let fixture = Fixture::new();
    let source = fixture.repository.to_str().expect("utf8");
    let added = fixture.rune(&["skills", "add", source]);
    assert!(added.status.success(), "{}", stderr(&added));
    let text = stdout(&added);
    assert!(text.contains("added pdf-tools to "), "{text}");
    assert!(text.contains("added sql-review to "), "{text}");

    let pdf = fixture.user_skills().join("pdf-tools");
    assert!(pdf.join("SKILL.md").is_file());
    assert!(
        pdf.join("helper.py").is_file(),
        "the skill's other files come too"
    );
    assert!(!pdf.join(".git").exists());
    let record: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(pdf.join(".rune-source.json")).expect("record"),
    )
    .expect("json");
    assert_eq!(record["source"], source);
    assert_eq!(record["commit"].as_str().map(str::len), Some(40));

    let listed = fixture.rune(&["skills", "list", "--json"]);
    assert!(listed.status.success(), "{}", stderr(&listed));
    let listed: serde_json::Value = serde_json::from_slice(&listed.stdout).expect("json");
    let names: Vec<&str> = listed
        .as_array()
        .expect("array")
        .iter()
        .filter_map(|skill| skill["name"].as_str())
        .collect();
    assert!(
        names.contains(&"pdf-tools") && names.contains(&"sql-review"),
        "{listed}"
    );
    let pdf_entry = listed
        .as_array()
        .expect("array")
        .iter()
        .find(|skill| skill["name"] == "pdf-tools")
        .expect("pdf-tools listed");
    assert_eq!(pdf_entry["description"], "Read PDFs");
    assert_eq!(pdf_entry["source"], source);

    // Adding again would overwrite, so it is refused until forced.
    let again = fixture.rune(&["skills", "add", source]);
    assert!(!again.status.success());
    assert!(
        stderr(&again).contains("already exists"),
        "{}",
        stderr(&again)
    );
    let forced = fixture.rune(&["skills", "add", source, "--ref", "next", "--force"]);
    assert!(forced.status.success(), "{}", stderr(&forced));
    let updated = std::fs::read_to_string(pdf.join("SKILL.md")).expect("skill");
    assert!(updated.contains("Read PDFs, next"), "{updated}");

    let removed = fixture.rune(&["skills", "remove", "pdf-tools"]);
    assert!(removed.status.success(), "{}", stderr(&removed));
    assert!(!pdf.exists());
    let missing = fixture.rune(&["skills", "remove", "pdf-tools"]);
    assert!(!missing.status.success());
    assert!(
        stderr(&missing).contains("no skill named `pdf-tools`"),
        "{}",
        stderr(&missing)
    );
}

#[test]
fn a_project_skill_goes_into_the_workspace() {
    let fixture = Fixture::new();
    let source = fixture.repository.to_str().expect("utf8");
    let added = fixture.rune(&["skills", "add", source, "--project"]);
    assert!(added.status.success(), "{}", stderr(&added));
    assert!(
        fixture
            .workspace
            .join("skills/sql-review/SKILL.md")
            .is_file()
    );
    assert!(!fixture.user_skills().join("sql-review").exists());
}

#[test]
fn a_repository_without_a_skill_is_refused_and_nothing_is_written() {
    let fixture = Fixture::new();
    let empty = fixture.root.join("empty-repo");
    std::fs::create_dir_all(&empty).expect("dir");
    git(&empty, &["init", "--quiet"]);
    std::fs::write(empty.join("README.md"), "nothing\n").expect("readme");
    git(&empty, &["add", "-A"]);
    git(&empty, &["commit", "--quiet", "-m", "empty"]);
    let added = fixture.rune(&["skills", "add", empty.to_str().expect("utf8")]);
    assert!(!added.status.success());
    assert!(
        stderr(&added).contains("holds no skill"),
        "{}",
        stderr(&added)
    );
    assert!(!fixture.user_skills().exists());
}

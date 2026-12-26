//! `rune skills`: list the skills a session sees, add skills from a git
//! repository, and remove added ones.
//!
//! Adding clones the repository shallowly with hooks, filters and the `ext`
//! transport disabled, so nothing in it runs. Only files are copied: symbolic
//! links and the repository's own metadata stay behind.

use std::fmt::Write as _;
use std::process::Command;

use camino::{Utf8Path, Utf8PathBuf};
use rune_context::skills::{self, SKILL_FILE, Skill};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::Paths;
use serde::Serialize;

/// The file beside an added skill that records where it came from.
pub const SOURCE_FILE: &str = ".rune-source.json";

/// Most files one added skill may hold.
const MAX_FILES: usize = 1_000;

/// Most bytes one added skill may hold.
const MAX_BYTES: u64 = 20 * 1024 * 1024;

/// Longest skill name, which is also its directory name.
const MAX_NAME: usize = 64;

/// Where `rune skills add` puts a skill.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scope {
    /// The user's skills, in the configuration root.
    User,
    /// The workspace's `skills` folder, shared through the repository.
    Project,
}

impl Scope {
    /// The folder skills of this scope live in.
    #[must_use]
    pub fn root(self, paths: &Paths, workspace: &Utf8Path) -> Utf8PathBuf {
        match self {
            Self::User => paths.managed_skills_dir(),
            Self::Project => workspace.join("skills"),
        }
    }
}

/// One skill as `rune skills` reports it.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Listed {
    /// The skill's name.
    pub name: String,
    /// What the skill says it is for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The skill's directory.
    pub path: String,
    /// The repository it was added from, when `rune skills add` added it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Where an added skill came from, kept beside it.
#[derive(Clone, Debug, Serialize, serde::Deserialize, PartialEq, Eq)]
struct Provenance {
    source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reference: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    commit: Option<String>,
}

fn listed(skill: &Skill) -> Listed {
    let directory = skill.directory();
    let source = std::fs::read_to_string(directory.join(SOURCE_FILE))
        .ok()
        .and_then(|text| serde_json::from_str::<Provenance>(&text).ok())
        .map(|source| source.source);
    Listed {
        name: skill.name.clone(),
        description: skill.description.clone(),
        path: rune_core::paths::display_path(directory.as_str()),
        source,
    }
}

/// Every skill a session in `workspace` sees, in precedence order.
///
/// # Errors
///
/// Returns the discovery error.
pub fn list(paths: &Paths, workspace: &Utf8Path) -> Result<Vec<Listed>> {
    let home = rune_core::paths::home_directory();
    let found = skills::discover(workspace, home.as_deref(), &paths.config_root)?;
    Ok(found.iter().map(listed).collect())
}

/// Renders a listing as text.
#[must_use]
pub fn render_list(skills: &[Listed]) -> String {
    if skills.is_empty() {
        return "no skills found\n".to_owned();
    }
    let width = skills
        .iter()
        .map(|skill| skill.name.chars().count())
        .max()
        .unwrap_or(0);
    let mut out = String::new();
    for skill in skills {
        let description = skill.description.as_deref().unwrap_or("");
        let _ = writeln!(out, "{:<width$}  {description}", skill.name);
        let _ = writeln!(out, "{:<width$}  {}", "", skill.path);
    }
    out
}

/// Renders the names with what each skill is for, a line each, for a session.
#[must_use]
pub fn render_names(skills: &[Listed]) -> String {
    if skills.is_empty() {
        return "no skills are found here; `rune skills add <repository>` in a shell adds some\n"
            .to_owned();
    }
    let names = skills.iter().map(|skill| skill.name.chars().count());
    let width = names.max().unwrap_or(0);
    let mut out = String::new();
    for skill in skills {
        let what = skill.description.as_deref().unwrap_or_default();
        let what = what.split_whitespace().collect::<Vec<_>>().join(" ");
        let _ = writeln!(
            out,
            "{}",
            format!("{:<width$}  {what}", skill.name).trim_end()
        );
    }
    out.push_str("the model reads one when it is needed; name it to have it read\n");
    out
}

/// What to add.
#[derive(Clone, Debug)]
pub struct AddRequest {
    /// A git URL or a local repository path.
    pub source: String,
    /// A branch or tag to take instead of the default branch.
    pub reference: Option<String>,
    /// Where the skills go.
    pub scope: Scope,
    /// Whether an added skill may replace one of the same name.
    pub force: bool,
}

/// Clones `request.source` and copies every skill in it into the scope's
/// folder. Returns the skills added.
///
/// # Errors
///
/// Returns an error when git is missing or the clone fails, when the
/// repository holds no skill, or when a skill of the same name exists and
/// `force` is off. Nothing is copied unless every skill can be.
pub fn add(paths: &Paths, workspace: &Utf8Path, request: &AddRequest) -> Result<Vec<Listed>> {
    let scratch = Scratch::new()?;
    let checkout = scratch.0.join("repository");
    clone(&request.source, request.reference.as_deref(), &checkout)?;
    let commit = head_commit(&checkout);
    let found = find_skills(&checkout);
    if found.is_empty() {
        return Err(RuneError::new(
            ErrorCode::NotFound,
            format!("`{}` holds no skill", request.source),
        )
        .with_hint(format!(
            "a skill is a folder with a {SKILL_FILE} file, at the top of the repository or one \
             or two folders down"
        )));
    }
    let root = request.scope.root(paths, workspace);
    let mut planned = Vec::with_capacity(found.len());
    for skill in &found {
        let name = checked_name(&skill.name)?;
        let destination = root.join(name);
        if destination.exists() && !request.force {
            return Err(RuneError::new(
                ErrorCode::AlreadyExists,
                format!("a skill named `{name}` already exists at {destination}"),
            )
            .with_hint("pass --force to replace it, or remove it with rune skills remove"));
        }
        measure(skill.directory())?;
        planned.push((skill, destination));
    }
    std::fs::create_dir_all(&root).map_err(|err| io_error(root.as_str(), &err))?;
    let mut added = Vec::with_capacity(planned.len());
    for (skill, destination) in planned {
        if destination.exists() {
            std::fs::remove_dir_all(&destination)
                .map_err(|err| io_error(destination.as_str(), &err))?;
        }
        copy_tree(skill.directory(), &destination)?;
        let source = Provenance {
            source: request.source.clone(),
            reference: request.reference.clone(),
            commit: commit.clone(),
        };
        let record = serde_json::to_string_pretty(&source).unwrap_or_default();
        std::fs::write(destination.join(SOURCE_FILE), record)
            .map_err(|err| io_error(destination.as_str(), &err))?;
        added.push(Listed {
            name: skill.name.clone(),
            description: skill.description.clone(),
            path: rune_core::paths::display_path(destination.as_str()),
            source: Some(request.source.clone()),
        });
    }
    Ok(added)
}

/// Removes a skill `rune skills add` or `install_skill` put in the scope's
/// folder. Returns the folder removed.
///
/// # Errors
///
/// Returns an error when the name is not a skill in that folder.
pub fn remove(paths: &Paths, workspace: &Utf8Path, name: &str, scope: Scope) -> Result<String> {
    let name = checked_name(name)?;
    let directory = scope.root(paths, workspace).join(name);
    if !directory.join(SKILL_FILE).is_file() {
        return Err(RuneError::new(
            ErrorCode::NotFound,
            format!(
                "no skill named `{name}` in {}",
                scope.root(paths, workspace)
            ),
        )
        .with_hint(match scope {
            Scope::User => "rune skills list shows every skill; pass --project for the workspace's",
            Scope::Project => "rune skills list shows every skill; leave out --project for yours",
        }));
    }
    std::fs::remove_dir_all(&directory).map_err(|err| io_error(directory.as_str(), &err))?;
    Ok(rune_core::paths::display_path(directory.as_str()))
}

/// Clones without running anything the repository could bring along.
fn clone(source: &str, reference: Option<&str>, into: &Utf8Path) -> Result<()> {
    if source.starts_with('-') {
        return Err(RuneError::invalid_field(
            "source",
            "a source cannot start with `-`",
        ));
    }
    let null_hooks = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let mut command = Command::new("git");
    command
        .args([
            "-c",
            "protocol.ext.allow=never",
            "-c",
            &format!("core.hooksPath={null_hooks}"),
            "-c",
            "filter.lfs.smudge=",
            "-c",
            "filter.lfs.process=",
            "-c",
            "filter.lfs.required=false",
            "clone",
            "--depth",
            "1",
            "--no-tags",
            "--quiet",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_LFS_SKIP_SMUDGE", "1");
    if let Some(reference) = reference {
        command.args(["--branch", reference]);
    }
    // git refuses the `\\?\` form of a Windows path, so both paths are
    // given in their plain spelling when it names the same place.
    command
        .arg("--")
        .arg(rune_core::paths::display_path(source))
        .arg(rune_core::paths::display_path(into.as_str()));
    let output = command.output().map_err(|err| {
        RuneError::new(
            ErrorCode::NotFound,
            format!("git could not be started: {err}"),
        )
        .with_hint("install git and make sure it is on PATH")
    })?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(RuneError::new(
        ErrorCode::TransportFailure,
        format!("git could not clone `{source}`: {}", stderr.trim()),
    ))
}

/// The commit the clone checked out, when git reports one.
fn head_commit(checkout: &Utf8Path) -> Option<String> {
    let checkout = rune_core::paths::display_path(checkout.as_str());
    let output = Command::new("git")
        .args(["-C", checkout.as_str(), "rev-parse", "HEAD"])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|commit| !commit.is_empty())
}

/// The skills a repository holds: the repository itself when it is one
/// skill, else its folders that are skills, else those one level further
/// down, such as `skills/<name>`.
fn find_skills(checkout: &Utf8Path) -> Vec<Skill> {
    if checkout.join(SKILL_FILE).is_file() {
        return skills::read_skill(checkout, checkout).into_iter().collect();
    }
    let top = skills::scan_dir(checkout).skills;
    if !top.is_empty() {
        return top;
    }
    let Ok(entries) = std::fs::read_dir(checkout) else {
        return Vec::new();
    };
    let mut folders: Vec<Utf8PathBuf> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| Utf8PathBuf::from_path_buf(entry.path()).ok())
        .filter(|path| path.file_name().is_some_and(|name| name != ".git"))
        .collect();
    folders.sort_unstable();
    folders
        .iter()
        .flat_map(|folder| skills::scan_dir(folder).skills)
        .collect()
}

/// A skill name that is safe as a folder name.
fn checked_name(name: &str) -> Result<&str> {
    let safe = !name.is_empty()
        && name.len() <= MAX_NAME
        && !name.starts_with('.')
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'));
    if safe {
        Ok(name)
    } else {
        Err(RuneError::invalid_field(
            "name",
            format!(
                "`{name}` is not a usable skill name: use letters, digits, `-`, `_` and `.`, at \
                 most {MAX_NAME} characters, not starting with `.`"
            ),
        ))
    }
}

/// Refuses a skill folder past the file or byte cap.
fn measure(directory: &Utf8Path) -> Result<()> {
    let mut files = 0_usize;
    let mut bytes = 0_u64;
    let mut pending = vec![directory.to_owned()];
    while let Some(folder) = pending.pop() {
        let entries = std::fs::read_dir(&folder).map_err(|err| io_error(folder.as_str(), &err))?;
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let Ok(path) = Utf8PathBuf::from_path_buf(entry.path()) else {
                continue;
            };
            if kind.is_dir() {
                if path.file_name() != Some(".git") {
                    pending.push(path);
                }
            } else if kind.is_file() {
                files = files.saturating_add(1);
                bytes = bytes.saturating_add(entry.metadata().map_or(0, |meta| meta.len()));
            }
        }
        if files > MAX_FILES || bytes > MAX_BYTES {
            return Err(RuneError::new(
                ErrorCode::LimitExceeded,
                format!(
                    "{directory} holds more than {MAX_FILES} files or {} MiB, which is too \
                     large for a skill",
                    MAX_BYTES / 1024 / 1024
                ),
            ));
        }
    }
    Ok(())
}

/// Copies regular files and folders, leaving links and `.git` behind.
fn copy_tree(from: &Utf8Path, to: &Utf8Path) -> Result<()> {
    std::fs::create_dir_all(to).map_err(|err| io_error(to.as_str(), &err))?;
    let entries = std::fs::read_dir(from).map_err(|err| io_error(from.as_str(), &err))?;
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name == ".git" || name == SOURCE_FILE {
            continue;
        }
        let source = from.join(name);
        let target = to.join(name);
        if kind.is_dir() {
            copy_tree(&source, &target)?;
        } else if kind.is_file() {
            std::fs::copy(&source, &target).map_err(|err| io_error(source.as_str(), &err))?;
        }
    }
    Ok(())
}

/// A temporary folder removed when it goes out of scope.
struct Scratch(Utf8PathBuf);

impl Scratch {
    fn new() -> Result<Self> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos());
        let base = Utf8PathBuf::from_path_buf(std::env::temp_dir()).map_err(|_| {
            RuneError::new(ErrorCode::InvalidState, "the temporary folder is not UTF-8")
        })?;
        let folder = base.join(format!("rune-skill-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&folder).map_err(|err| io_error(folder.as_str(), &err))?;
        Ok(Self(folder))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn io_error(what: &str, err: &std::io::Error) -> RuneError {
    RuneError::new(ErrorCode::IoFailure, format!("{what}: {err}"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;

    #[test]
    fn a_skill_name_must_be_a_plain_folder_name() {
        assert_eq!(checked_name("pdf-tools").ok(), Some("pdf-tools"));
        for bad in ["", ".hidden", "../up", "a/b", "a\\b", "name with space"] {
            assert!(checked_name(bad).is_err(), "{bad}");
        }
        assert!(checked_name(&"x".repeat(MAX_NAME + 1)).is_err());
    }

    #[test]
    fn a_source_cannot_pass_itself_off_as_an_option() {
        let dir = tempfile::tempdir().expect("dir");
        let into = Utf8PathBuf::from_path_buf(dir.path().join("x")).expect("utf8");
        let err = clone("--upload-pack=touch pwned", None, &into).expect_err("refused");
        assert!(err.to_string().contains("cannot start with `-`"), "{err}");
    }
}

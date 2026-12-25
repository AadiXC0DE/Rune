//! Named agent profiles.
//!
//! A profile is a markdown file with a frontmatter block: a description, and
//! optionally a model, an effort, a permission mode and a tool allow list. The
//! body is extra instructions. The same file serves as a subagent role, so a
//! user writes one format whether they start a session with it or delegate to
//! it.
//!
//! Profiles are read from `.rune/agents/<name>.md` in the workspace and from
//! `agents/<name>.md` under the configuration root. A project profile shadows
//! a user profile of the same name. A repository can be changed by anyone who
//! can open a pull request, so a project profile that asks for `full-access`
//! is refused unless the user approved the project with it, and in an approved
//! project so is any profile that was added or changed since.

use std::io::Read as _;

use camino::{Utf8Path, Utf8PathBuf};
use serde::Serialize;

use crate::config::{Effort, PermissionMode};
use crate::error::{ErrorCode, Result, RuneError};

/// Directory holding project profiles and roles, relative to the workspace.
pub const PROJECT_DIR: &str = ".rune/agents";

/// Directory holding user profiles, relative to the configuration root.
pub const USER_DIR: &str = "agents";

/// File extension of a profile.
pub const EXTENSION: &str = "md";

/// Largest profile file accepted.
pub const MAX_PROFILE_BYTES: usize = 32 * 1024;

/// Largest body accepted, the same cap a subagent role's instructions have.
pub const MAX_INSTRUCTIONS_BYTES: usize = 16 * 1024;

/// Most tool names an allow list may hold.
pub const MAX_TOOLS: usize = 128;

/// Most profiles read from one directory.
const MAX_PROFILES: usize = 256;

/// Where a profile was read from.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// The configuration root.
    User,
    /// The workspace.
    Project,
}

impl Origin {
    /// Returns the wire representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

/// What the user's approval of a project says about one of its files.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Approval {
    /// The project is not approved.
    None,
    /// The file is as it was when the project was approved.
    Approved,
    /// The project was approved before what it brought was recorded.
    Unrecorded,
    /// The file was not there when the project was approved.
    Added,
    /// The file reads differently than when the project was approved.
    Changed,
}

/// Looks up the approval of a project profile by its name and its text.
pub type Approvals<'a> = &'a dyn Fn(&str, &str) -> Approval;

/// One parsed profile.
#[derive(Clone, PartialEq, Eq, Debug, Serialize)]
pub struct AgentProfile {
    /// Name, the file stem.
    pub name: String,
    /// One line describing the profile, shown in listings.
    pub description: String,
    /// Model the profile runs on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Reasoning effort the profile asks for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// Permission mode the profile asks for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<PermissionMode>,
    /// Tools the profile may use; absent means every tool.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// Instructions, the body of the file.
    pub instructions: String,
    /// Frontmatter keys this reader does not know, each named once.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unknown_keys: Vec<String>,
    /// Where it was read from.
    pub origin: Origin,
    /// The file it was read from.
    pub source: Utf8PathBuf,
}

impl AgentProfile {
    /// Parses a profile from its text.
    ///
    /// `description` is required. `permission_mode` and `effort` must be
    /// values the settings accept. An unknown key is kept in
    /// [`unknown_keys`](Self::unknown_keys) rather than refused, so a listing
    /// can point at a misspelling without the profile disappearing.
    pub fn parse(name: &str, text: &str, origin: Origin, source: &Utf8Path) -> Result<Self> {
        check_name(name)?;
        let invalid = |reason: String| {
            RuneError::new(ErrorCode::InvalidConfiguration, reason)
                .with_hint(format!("fix the frontmatter of {source}"))
        };
        let (pairs, body) = crate::frontmatter::split(text)
            .map_err(|reason| invalid(format!("agent profile `{name}`: {reason}")))?;
        let mut description = None;
        let mut model = None;
        let mut effort = None;
        let mut permission_mode = None;
        let mut tools = None;
        let mut unknown_keys: Vec<String> = Vec::new();
        for (key, value) in pairs {
            match key.as_str() {
                "description" => description = Some(value),
                "model" => model = (!value.is_empty()).then_some(value),
                "effort" => {
                    effort = Some(Effort::from_name(&value).ok_or_else(|| {
                        invalid(format!(
                            "agent profile `{name}`: `{value}` is not an effort; accepted: auto, none, minimal, low, medium, high, xhigh, max"
                        ))
                    })?);
                }
                "permission_mode" | "permission-mode" => {
                    permission_mode = Some(PermissionMode::from_name(&value).ok_or_else(|| {
                        invalid(format!(
                            "agent profile `{name}`: `{value}` is not a permission mode; accepted: ask, auto, full-access"
                        ))
                    })?);
                }
                "tools" => {
                    tools =
                        Some(parse_tools(&value).map_err(|reason| {
                            invalid(format!("agent profile `{name}`: {reason}"))
                        })?);
                }
                other => {
                    if !unknown_keys.iter().any(|known| known == other) {
                        unknown_keys.push(other.to_owned());
                    }
                }
            }
        }
        let description = description
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
            .ok_or_else(|| {
                invalid(format!(
                    "agent profile `{name}` has no description; add `description: ...` to its frontmatter"
                ))
            })?;
        let instructions = body.trim().to_owned();
        if instructions.len() > MAX_INSTRUCTIONS_BYTES {
            return Err(RuneError::too_large(
                "agent profile instructions",
                instructions.len(),
                MAX_INSTRUCTIONS_BYTES,
            ));
        }
        Ok(Self {
            name: name.to_owned(),
            description,
            model,
            effort,
            permission_mode,
            tools,
            instructions,
            unknown_keys,
            origin,
            source: source.to_owned(),
        })
    }

    /// Returns the line naming the keys this profile declares but nothing
    /// reads, or `None` when there are none.
    #[must_use]
    pub fn unknown_notice(&self) -> Option<String> {
        (!self.unknown_keys.is_empty()).then(|| {
            format!(
                "agent profile `{}`: ignored unknown frontmatter key {} in {}",
                self.name,
                self.unknown_keys.join(", "),
                self.source
            )
        })
    }

    /// Refuses a project profile the user has to approve first.
    ///
    /// A project file cannot set `full-access` in configuration, so a profile
    /// in the same repository cannot either, unless the user approved it. An
    /// approval is of the profiles as they were, so one that was added or
    /// changed since is refused whatever it asks for. Without an approval, a
    /// profile that asks for less carries no authority and is kept.
    pub fn check_authority(&self, approval: Approval) -> Result<()> {
        let full = self.permission_mode == Some(PermissionMode::FullAccess);
        let reason = match approval {
            _ if self.origin == Origin::User => return Ok(()),
            Approval::Approved => return Ok(()),
            Approval::Added => "was added after the project was approved",
            Approval::Changed => "changed after the project was approved",
            _ if !full => return Ok(()),
            Approval::None => "asks for full-access, which a project file cannot grant",
            Approval::Unrecorded => {
                "asks for full-access, and Rune did not record it when the project was approved"
            }
        };
        let hint = if approval == Approval::None {
            format!(
                "run `rune projects approve` to trust this project, or move {} to the user agents directory",
                self.source
            )
        } else {
            format!("read {}, then run `rune projects approve`", self.source)
        };
        Err(RuneError::new(
            ErrorCode::KeyNotAllowedInScope,
            format!("agent profile `{}` {reason}", self.name),
        )
        .with_hint(hint))
    }
}

/// Profiles found in both directories, with what went wrong along the way.
#[derive(Clone, Debug, Default)]
pub struct Discovery {
    /// Usable profiles, project shadowing user, ordered by name.
    pub profiles: Vec<AgentProfile>,
    /// One line per file that was skipped or loaded with a warning.
    pub diagnostics: Vec<String>,
}

impl Discovery {
    /// Returns the profile with this name.
    #[must_use]
    pub fn find(&self, name: &str) -> Option<&AgentProfile> {
        self.profiles.iter().find(|profile| profile.name == name)
    }
}

/// Reads every profile under the workspace and the configuration root.
///
/// A file that cannot be read or parsed, and a project profile refused by
/// [`AgentProfile::check_authority`], is left out with a diagnostic. A project
/// profile shadowing a user one is noted, because which one runs matters.
#[must_use]
pub fn discover(
    workspace: &Utf8Path,
    config_root: Option<&Utf8Path>,
    approvals: Approvals<'_>,
) -> Discovery {
    let mut out = Discovery::default();
    let mut user = Vec::new();
    if let Some(root) = config_root {
        read_dir(
            &root.join(USER_DIR),
            Origin::User,
            approvals,
            &mut user,
            &mut out.diagnostics,
        );
    }
    let mut project = Vec::new();
    if let Some(dir) = project_dir(workspace) {
        read_dir(
            &dir,
            Origin::Project,
            approvals,
            &mut project,
            &mut out.diagnostics,
        );
    }
    for profile in project {
        if let Some(shadowed) = user
            .iter()
            .position(|other: &AgentProfile| other.name == profile.name)
        {
            let shadowed = user.remove(shadowed);
            out.diagnostics.push(format!(
                "agent profile `{}`: {} shadows {}",
                profile.name, profile.source, shadowed.source
            ));
        }
        out.profiles.push(profile);
    }
    out.profiles.extend(user);
    crate::sort::by(&mut out.profiles, |a, b| a.name.cmp(&b.name));
    for profile in &out.profiles {
        if let Some(notice) = profile.unknown_notice() {
            out.diagnostics.push(notice);
        }
    }
    out
}

/// Loads one profile by name, the project's first, then the user's.
///
/// Returns `Ok(None)` when neither directory has it, so a caller with another
/// kind of definition can fall back to it.
pub fn load(
    workspace: &Utf8Path,
    config_root: Option<&Utf8Path>,
    name: &str,
    approvals: Approvals<'_>,
) -> Result<Option<AgentProfile>> {
    check_name(name)?;
    let file = format!("{name}.{EXTENSION}");
    if let Some(dir) = project_dir(workspace) {
        let path = dir.join(&file);
        if let Some(text) = read_profile(&path, Origin::Project)? {
            let profile = AgentProfile::parse(name, &text, Origin::Project, &path)?;
            profile.check_authority(approvals(name, &text))?;
            return Ok(Some(profile));
        }
    }
    if let Some(root) = config_root {
        let path = root.join(USER_DIR).join(&file);
        if let Some(text) = read_profile(&path, Origin::User)? {
            return AgentProfile::parse(name, &text, Origin::User, &path).map(Some);
        }
    }
    Ok(None)
}

/// Loads one profile by name, or reports that none exists.
pub fn require(
    workspace: &Utf8Path,
    config_root: Option<&Utf8Path>,
    name: &str,
    approvals: Approvals<'_>,
) -> Result<AgentProfile> {
    load(workspace, config_root, name, approvals)?.ok_or_else(|| {
        RuneError::new(
            ErrorCode::NotFound,
            format!("agent profile `{name}` was not found"),
        )
        .with_hint(format!(
            "add {PROJECT_DIR}/{name}.{EXTENSION} or {USER_DIR}/{name}.{EXTENSION} under the configuration directory"
        ))
    })
}

/// Checks a profile name: 1 to 64 ASCII letters, digits, hyphens or
/// underscores, so a name can never be a path.
pub fn check_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(RuneError::invalid_field(
            "agent",
            "agent names must be 1 to 64 ASCII letters, digits, hyphens, or underscores",
        ));
    }
    Ok(())
}

/// Reads a tool allow list: names separated by commas, optionally inside
/// brackets, each optionally quoted.
fn parse_tools(value: &str) -> std::result::Result<Vec<String>, String> {
    let inner = value.trim();
    let inner = inner
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(inner);
    let mut tools: Vec<String> = Vec::new();
    for raw in inner.split(',') {
        let tool = raw.trim().trim_matches(['"', '\'']).trim();
        if tool.is_empty() {
            continue;
        }
        if tool.len() > 128
            || !tool.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':')
            })
        {
            return Err(format!("`{tool}` is not a tool name"));
        }
        if !tools.iter().any(|known| known == tool) {
            tools.push(tool.to_owned());
        }
    }
    if tools.len() > MAX_TOOLS {
        return Err(format!("the tool list names more than {MAX_TOOLS} tools"));
    }
    Ok(tools)
}

/// The project profile directory, when it is a real directory inside the
/// workspace. A linked `.rune` or `agents` directory is not followed, because
/// it could pull definitions in from outside the repository.
fn project_dir(workspace: &Utf8Path) -> Option<Utf8PathBuf> {
    let mut path = workspace.to_owned();
    for component in [".rune", "agents"] {
        path.push(component);
        let metadata = std::fs::symlink_metadata(&path).ok()?;
        if metadata.is_symlink() || !metadata.is_dir() {
            return None;
        }
    }
    Some(path)
}

/// Reads one profile file. A missing file is `None`. A project file must be a
/// regular file and not a link; any file must be within the size cap.
fn read_profile(path: &Utf8Path, origin: Origin) -> Result<Option<String>> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    if (origin == Origin::Project && metadata.is_symlink())
        || !std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
    {
        return Err(RuneError::new(
            ErrorCode::UnsafePath,
            format!("agent profile {path} must be a regular file"),
        ));
    }
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(
        u64::try_from(MAX_PROFILE_BYTES)
            .unwrap_or(u64::MAX)
            .saturating_add(1),
    )
    .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_PROFILE_BYTES {
        return Err(RuneError::too_large(
            "agent profile",
            bytes.len(),
            MAX_PROFILE_BYTES,
        ));
    }
    let text = crate::encoding::text(&bytes, false).ok_or_else(|| {
        RuneError::new(
            ErrorCode::InvalidConfiguration,
            format!("agent profile {path} is not text"),
        )
    })?;
    Ok(Some(text))
}

/// Reads every `*.md` file in one directory into `out`, reporting the ones
/// that fail.
fn read_dir(
    dir: &Utf8Path,
    origin: Origin,
    approvals: Approvals<'_>,
    out: &mut Vec<AgentProfile>,
    diagnostics: &mut Vec<String>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<Utf8PathBuf> = entries
        .filter_map(std::result::Result::ok)
        .filter_map(|entry| Utf8PathBuf::from_path_buf(entry.path()).ok())
        .filter(|path| path.extension() == Some(EXTENSION))
        .collect();
    paths.sort_unstable();
    for path in paths.into_iter().take(MAX_PROFILES) {
        let Some(name) = path.file_stem().map(str::to_owned) else {
            continue;
        };
        let loaded = check_name(&name)
            .and_then(|()| read_profile(&path, origin))
            .and_then(|text| {
                text.map(|text| {
                    let profile = AgentProfile::parse(&name, &text, origin, &path)?;
                    profile.check_authority(approvals(&name, &text))?;
                    Ok(profile)
                })
                .transpose()
            });
        match loaded {
            Ok(Some(profile)) => out.push(profile),
            Ok(None) => {}
            Err(err) => diagnostics.push(format!("skipped {path}: {err}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Approvals<'static> = &|_, _| Approval::None;

    fn roots() -> (tempfile::TempDir, Utf8PathBuf, Utf8PathBuf) {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = Utf8PathBuf::from_path_buf(temp.path().to_owned()).expect("UTF-8");
        let workspace = base.join("work");
        let config = base.join("config");
        std::fs::create_dir_all(workspace.join(PROJECT_DIR)).expect("project dir");
        std::fs::create_dir_all(config.join(USER_DIR)).expect("user dir");
        (temp, workspace, config)
    }

    fn parse(text: &str) -> Result<AgentProfile> {
        AgentProfile::parse(
            "reviewer",
            text,
            Origin::Project,
            Utf8Path::new("reviewer.md"),
        )
    }

    #[test]
    fn a_full_profile_parses() {
        let profile = parse(
            "---\ndescription: Reviews changes\nmodel: small-model\neffort: High\npermission_mode: ask\ntools: [read_file, \"grep\", read_file]\n---\n\nReview only.\n",
        )
        .expect("parse");
        assert_eq!(profile.description, "Reviews changes");
        assert_eq!(profile.model.as_deref(), Some("small-model"));
        assert_eq!(profile.effort, Some(Effort::High));
        assert_eq!(profile.permission_mode, Some(PermissionMode::Ask));
        assert_eq!(
            profile.tools.as_deref(),
            Some(["read_file".to_owned(), "grep".to_owned()].as_slice())
        );
        assert_eq!(profile.instructions, "Review only.");
        assert!(profile.unknown_keys.is_empty());
    }

    #[test]
    fn absent_tools_mean_every_tool_and_an_empty_list_means_none() {
        let profile = parse("---\ndescription: d\n---\n").expect("parse");
        assert_eq!(profile.tools, None);
        assert_eq!(profile.instructions, "");
        let profile = parse("---\ndescription: d\ntools: []\n---\n").expect("parse");
        assert_eq!(profile.tools, Some(Vec::new()));
        let profile = parse("---\ndescription: d\ntools: read_file, grep\n---\n").expect("parse");
        assert_eq!(profile.tools.map(|tools| tools.len()), Some(2));
    }

    #[test]
    fn every_permission_spelling_the_settings_accept_is_accepted() {
        for (raw, mode) in [
            ("ask", PermissionMode::Ask),
            ("auto", PermissionMode::Auto),
            ("full-access", PermissionMode::FullAccess),
            ("full_access", PermissionMode::FullAccess),
        ] {
            let profile = parse(&format!(
                "---\ndescription: d\npermission_mode: {raw}\n---\n"
            ))
            .expect(raw);
            assert_eq!(profile.permission_mode, Some(mode), "{raw}");
        }
    }

    #[test]
    fn a_missing_description_is_refused() {
        for text in [
            "Body only\n",
            "---\nmodel: m\n---\nBody\n",
            "---\ndescription:   \n---\nBody\n",
        ] {
            let err = parse(text).expect_err(text);
            assert_eq!(err.code(), ErrorCode::InvalidConfiguration, "{text}");
            assert!(err.to_string().contains("no description"), "{err}");
        }
    }

    #[test]
    fn a_bad_permission_mode_or_effort_is_refused() {
        let err = parse("---\ndescription: d\npermission_mode: root\n---\n").expect_err("mode");
        assert!(err.to_string().contains("not a permission mode"), "{err}");
        let err = parse("---\ndescription: d\neffort: loud\n---\n").expect_err("effort");
        assert!(err.to_string().contains("not an effort"), "{err}");
        let err = parse("---\ndescription: d\ntools: [read file]\n---\n").expect_err("tools");
        assert!(err.to_string().contains("not a tool name"), "{err}");
        assert!(parse("---\ndescription: d\n").is_err());
        assert!(parse("---\ndescription d\n---\n").is_err());
        let long = format!(
            "---\ndescription: d\n---\n{}",
            "a".repeat(MAX_INSTRUCTIONS_BYTES + 1)
        );
        assert_eq!(parse(&long).expect_err("long").code(), ErrorCode::TooLarge);
    }

    #[test]
    fn an_unknown_key_is_kept_and_diagnosed() {
        let profile =
            parse("---\ndescription: d\npermision_mode: ask\ncolor: red\ncolor: blue\n---\n")
                .expect("parse");
        assert_eq!(profile.unknown_keys, ["permision_mode", "color"]);
        assert_eq!(profile.permission_mode, None);
        let notice = profile.unknown_notice().expect("notice");
        assert!(notice.contains("permision_mode, color"), "{notice}");

        let (_temp, workspace, config) = roots();
        std::fs::write(
            workspace.join(PROJECT_DIR).join("odd.md"),
            "---\ndescription: d\nmystery: 1\n---\n",
        )
        .expect("write");
        let found = discover(&workspace, Some(&config), NONE);
        assert!(found.find("odd").is_some());
        assert!(
            found
                .diagnostics
                .iter()
                .any(|line| line.contains("mystery")),
            "{:?}",
            found.diagnostics
        );
    }

    #[test]
    fn names_that_could_be_paths_are_refused() {
        let (_temp, workspace, config) = roots();
        for name in ["", "../x", "a/b", "a\\b", "a b", ".", "r\u{f4}le"] {
            assert_eq!(
                load(&workspace, Some(&config), name, NONE)
                    .expect_err(name)
                    .code(),
                ErrorCode::InvalidField
            );
        }
    }

    #[test]
    fn a_project_profile_shadows_a_user_profile() {
        let (_temp, workspace, config) = roots();
        std::fs::write(
            config.join(USER_DIR).join("docs.md"),
            "---\ndescription: user docs\n---\nUser.\n",
        )
        .expect("user");
        std::fs::write(
            config.join(USER_DIR).join("fast.md"),
            "---\ndescription: user fast\nmodel: quick\n---\n",
        )
        .expect("user");
        std::fs::write(
            workspace.join(PROJECT_DIR).join("docs.md"),
            "---\ndescription: project docs\n---\nProject.\n",
        )
        .expect("project");

        let docs = require(&workspace, Some(&config), "docs", NONE).expect("docs");
        assert_eq!(docs.origin, Origin::Project);
        assert_eq!(docs.instructions, "Project.");
        let fast = require(&workspace, Some(&config), "fast", NONE).expect("fast");
        assert_eq!(fast.origin, Origin::User);
        assert_eq!(
            require(&workspace, Some(&config), "missing", NONE)
                .expect_err("missing")
                .code(),
            ErrorCode::NotFound
        );

        let found = discover(&workspace, Some(&config), NONE);
        let names: Vec<(&str, Origin)> = found
            .profiles
            .iter()
            .map(|profile| (profile.name.as_str(), profile.origin))
            .collect();
        assert_eq!(names, [("docs", Origin::Project), ("fast", Origin::User)]);
        assert!(
            found
                .diagnostics
                .iter()
                .any(|line| line.contains("shadows")),
            "{:?}",
            found.diagnostics
        );
    }

    #[test]
    fn a_project_profile_cannot_ask_for_full_access_unless_trusted() {
        let (_temp, workspace, config) = roots();
        let text =
            "---\ndescription: d\nmodel: m\neffort: low\npermission_mode: full-access\n---\n";
        std::fs::write(workspace.join(PROJECT_DIR).join("yolo.md"), text).expect("project");
        let err = require(&workspace, Some(&config), "yolo", NONE).expect_err("untrusted");
        assert_eq!(err.code(), ErrorCode::KeyNotAllowedInScope);
        assert!(err.to_string().contains("full-access"), "{err}");
        let found = discover(&workspace, Some(&config), NONE);
        assert!(found.find("yolo").is_none());
        assert!(
            found
                .diagnostics
                .iter()
                .any(|line| line.contains("full-access")),
            "{:?}",
            found.diagnostics
        );

        let trusted = require(&workspace, Some(&config), "yolo", &|_, _| {
            Approval::Approved
        })
        .expect("trusted");
        assert_eq!(trusted.permission_mode, Some(PermissionMode::FullAccess));
        assert!(
            discover(&workspace, Some(&config), &|_, _| Approval::Approved)
                .find("yolo")
                .is_some()
        );

        // An approval is of the profiles as they were, whatever one asks for now.
        for (approval, why) in [
            (Approval::Added, "was added after"),
            (Approval::Changed, "changed after"),
        ] {
            let err = require(&workspace, Some(&config), "yolo", &|_, _| approval)
                .expect_err("not what was approved");
            assert!(err.to_string().contains(why), "{err}");
            assert!(
                err.hint()
                    .is_some_and(|hint| hint.contains("rune projects approve")),
                "{err}"
            );
        }

        // Asking for less than full access needs no trust.
        std::fs::write(
            workspace.join(PROJECT_DIR).join("yolo.md"),
            text.replace("full-access", "ask"),
        )
        .expect("project");
        assert!(require(&workspace, Some(&config), "yolo", NONE).is_ok());

        // The user's own file is the user's decision.
        std::fs::remove_file(workspace.join(PROJECT_DIR).join("yolo.md")).expect("remove");
        std::fs::write(config.join(USER_DIR).join("yolo.md"), text).expect("user");
        assert!(require(&workspace, Some(&config), "yolo", NONE).is_ok());
    }

    #[test]
    fn oversized_and_nonregular_files_are_refused() {
        let (_temp, workspace, config) = roots();
        let dir = workspace.join(PROJECT_DIR);
        std::fs::write(
            dir.join("big.md"),
            format!(
                "---\ndescription: d\n---\n{}",
                "a".repeat(MAX_PROFILE_BYTES)
            ),
        )
        .expect("big");
        assert_eq!(
            require(&workspace, Some(&config), "big", NONE)
                .expect_err("big")
                .code(),
            ErrorCode::TooLarge
        );
        std::fs::create_dir(dir.join("folder.md")).expect("folder");
        assert_eq!(
            require(&workspace, Some(&config), "folder", NONE)
                .expect_err("folder")
                .code(),
            ErrorCode::UnsafePath
        );
        let found = discover(&workspace, Some(&config), NONE);
        assert!(found.profiles.is_empty());
        assert_eq!(found.diagnostics.len(), 2, "{:?}", found.diagnostics);
    }

    #[cfg(unix)]
    #[test]
    fn project_links_are_not_followed() {
        use std::os::unix::fs::symlink;

        let (_temp, workspace, config) = roots();
        let outside = tempfile::tempdir().expect("outside");
        let target = outside.path().join("role.md");
        std::fs::write(&target, "---\ndescription: SECRET\n---\n").expect("outside");
        symlink(&target, workspace.join(PROJECT_DIR).join("linked.md")).expect("link");
        assert_eq!(
            require(&workspace, Some(&config), "linked", NONE)
                .expect_err("link")
                .code(),
            ErrorCode::UnsafePath
        );
        std::fs::remove_dir_all(workspace.join(PROJECT_DIR)).expect("remove");
        symlink(outside.path(), workspace.join(PROJECT_DIR)).expect("dir link");
        std::fs::rename(&target, outside.path().join("dirlinked.md")).expect("rename");
        assert_eq!(
            require(&workspace, Some(&config), "dirlinked", NONE)
                .expect_err("not followed")
                .code(),
            ErrorCode::NotFound
        );
    }
}

//! The user's approvals of project files that widen what runs.
//!
//! An approval names the SHA-256 digest of the exact bytes it covers, so any
//! change to the file asks again. Approvals live in user state, where a
//! repository cannot write them and a clone carries none.

use rune_core::SortedMap;

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::agent_profile::{self, Approval};
use rune_core::config::{Diagnostic, Hook, PermissionMode};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::Paths;
use rune_policy::trust::{TrustStore, WorkspaceTrust, canonical_workspace};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// The project hooks file, relative to the workspace.
pub const HOOKS_FILE: &str = ".rune/hooks.toml";
const APPROVALS_FILE: &str = "project-approvals.json";
/// Said of a connection that the project may use.
const AGREED: &str = "agreed";
const MAX_APPROVALS_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Record {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hooks: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rules: Option<String>,
    /// The digest of each approved MCP server definition, by server name.
    #[serde(default, skip_serializing_if = "SortedMap::is_empty")]
    servers: SortedMap<String, String>,
    /// The digest of each tool and agent profile file there was, as
    /// [`file_key`] names it. `None` in an approval older than this record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    files: Option<SortedMap<String, String>>,
    /// What the user said of each connection the project asked for, by name:
    /// [`AGREED`] or anything else for a no.
    #[serde(default, skip_serializing_if = "SortedMap::is_empty")]
    accounts: SortedMap<String, String>,
}

/// Approved digests, keyed by canonical workspace.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Approvals {
    workspaces: SortedMap<String, Record>,
}

fn approvals_file(paths: &Paths) -> Utf8PathBuf {
    paths.state_root.join(APPROVALS_FILE)
}

/// Reads the approvals that hold. A missing file approves nothing; a damaged one
/// is an error rather than a silent loss of what the user approved.
///
/// Refusing a project takes back what it was given before, so nothing recorded
/// for a refused one is returned, whichever version left it there.
pub fn load(paths: &Paths) -> Result<Approvals> {
    let mut approvals = read(paths)?;
    for (workspace, decision) in TrustStore::load(&paths.trust_file())?.entries() {
        if decision == WorkspaceTrust::Rejected {
            approvals.workspaces.remove(workspace);
        }
    }
    Ok(approvals)
}

fn read(paths: &Paths) -> Result<Approvals> {
    let path = approvals_file(paths);
    let Some(text) = rune_core::paths::read_private(&path, MAX_APPROVALS_BYTES)? else {
        return Ok(Approvals::default());
    };
    if text.trim().is_empty() {
        return Ok(Approvals::default());
    }
    serde_json::from_str(&text).map_err(|err| {
        RuneError::new(
            ErrorCode::CorruptRecord,
            format!("the project approvals could not be read: {err}"),
        )
        .with_hint(format!("move `{path}` aside to start from no approvals"))
    })
}

/// The SHA-256 of `bytes`, in lower-case hex.
pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// The digest of a JSON definition with its object keys in sorted order, so
/// reordering a definition's keys keeps its approval while any change to a
/// value, such as the command a server runs, needs approval again.
#[must_use]
pub fn definition_digest(value: &serde_json::Value) -> String {
    fn sorted(value: &serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                rune_core::sort::by(&mut keys, Ord::cmp);
                serde_json::Value::Object(
                    keys.into_iter()
                        .filter_map(|key| map.get(key).map(|item| (key.clone(), sorted(item))))
                        .collect(),
                )
            }
            serde_json::Value::Array(items) => {
                serde_json::Value::Array(items.iter().map(sorted).collect())
            }
            other => other.clone(),
        }
    }
    digest(sorted(value).to_string().as_bytes())
}

fn key(workspace: &Utf8Path) -> String {
    canonical_workspace(workspace).into_string()
}

impl Approvals {
    /// Whether the hooks file with this digest is approved for the workspace.
    pub fn hooks_approved(&self, workspace: &Utf8Path, digest: &str) -> bool {
        self.workspaces
            .get(&key(workspace))
            .and_then(|record| record.hooks.as_deref())
            == Some(digest)
    }

    /// Approves the hooks file with this digest for the workspace.
    pub fn approve_hooks(&mut self, workspace: &Utf8Path, digest: &str) {
        self.workspaces.entry(key(workspace)).or_default().hooks = Some(digest.to_owned());
    }

    /// Whether the rules file with this digest is approved for the workspace.
    pub fn rules_approved(&self, workspace: &Utf8Path, digest: &str) -> bool {
        self.workspaces
            .get(&key(workspace))
            .and_then(|record| record.rules.as_deref())
            == Some(digest)
    }

    /// Approves the rules file with this digest for the workspace.
    pub fn approve_rules(&mut self, workspace: &Utf8Path, digest: &str) {
        self.workspaces.entry(key(workspace)).or_default().rules = Some(digest.to_owned());
    }

    /// Whether the MCP server `name` is approved for the workspace with the
    /// definition this digest names.
    pub fn server_approved(&self, workspace: &Utf8Path, name: &str, digest: &str) -> bool {
        self.workspaces
            .get(&key(workspace))
            .and_then(|record| record.servers.get(name))
            .map(String::as_str)
            == Some(digest)
    }

    /// Whether an approval of the workspace recorded a definition for the MCP
    /// server `name` at all. Approvals recorded before definitions were kept
    /// have none, and need approving again.
    pub fn server_recorded(&self, workspace: &Utf8Path, name: &str) -> bool {
        self.workspaces
            .get(&key(workspace))
            .is_some_and(|record| record.servers.contains_key(name))
    }

    /// Records the approved MCP server definitions for the workspace,
    /// replacing any earlier set: an approval covers the file as it is now.
    pub fn approve_servers(&mut self, workspace: &Utf8Path, servers: SortedMap<String, String>) {
        self.workspaces.entry(key(workspace)).or_default().servers = servers;
    }

    /// Records the tools and agent profiles of the workspace as approved,
    /// replacing any earlier set.
    pub fn approve_files(&mut self, workspace: &Utf8Path, brought: &[Brought]) {
        let files = brought
            .iter()
            .map(|file| (file_key(file.kind, &file.name), file.digest.clone()));
        self.workspaces.entry(key(workspace)).or_default().files =
            Some(files.into_iter().collect());
    }

    /// What the user said when the project asked for a connection of theirs.
    pub fn account(&self, workspace: &Utf8Path, name: &str) -> Option<bool> {
        let record = self.workspaces.get(&key(workspace))?;
        record.accounts.get(name).map(|said| said == AGREED)
    }

    /// Records what the user said to it.
    pub fn answer_account(&mut self, workspace: &Utf8Path, name: &str, agreed: bool) {
        let record = self.workspaces.entry(key(workspace)).or_default();
        let said = if agreed { AGREED } else { "refused" };
        record.accounts.insert(name.to_owned(), said.to_owned());
    }

    /// Clears every approval of the workspace.
    pub fn reset(&mut self, workspace: &Utf8Path) {
        self.workspaces.remove(&key(workspace));
    }

    /// Writes the approvals, readable only by their owner.
    pub fn save(&self, paths: &Paths) -> Result<()> {
        let text = serde_json::to_string_pretty(self)?;
        rune_core::paths::create_dir_private(&paths.state_root)?;
        rune_core::paths::write_private(&approvals_file(paths), &text)
    }
}

/// The kinds of project file that are approved one by one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// A command tool, `.rune/tools/<name>.toml`.
    Tool,
    /// An agent profile, `.rune/agents/<name>.md`.
    Profile,
}

fn file_key(kind: Kind, name: &str) -> String {
    let word = match kind {
        Kind::Tool => "tool",
        Kind::Profile => "agent profile",
    };
    format!("{word} {name}")
}

/// A tool or an agent profile the project brings.
#[derive(Clone, Debug)]
pub struct Brought {
    kind: Kind,
    name: String,
    digest: String,
    /// What it runs or asks for, as the user reviews it.
    does: String,
    /// Whether it needs the approval even where none was given yet.
    guarded: bool,
}

/// The tools and agent profiles of a workspace, as they are now.
pub fn brought(workspace: &Utf8Path) -> Vec<Brought> {
    let files = std::cell::RefCell::new(Vec::new());
    let add = |kind, name: &str, text: &str| {
        files.borrow_mut().push(Brought {
            kind,
            name: name.to_owned(),
            digest: digest(text.as_bytes()),
            does: "cannot be used as it is".to_owned(),
            guarded: true,
        });
    };
    let tools = rune_tools::command_tool::read_directory(
        &workspace.join(crate::command_tools::PROJECT_DIR),
        &mut |name, text| {
            add(Kind::Tool, name, text);
            true
        },
    );
    let profiles = agent_profile::discover(workspace, None, &|name, text| {
        add(Kind::Profile, name, text);
        Approval::Approved
    });
    let mut files = files.into_inner();
    for file in &mut files {
        let same = |name: &String| *name == file.name;
        match file.kind {
            Kind::Tool => {
                if let Some(tool) = tools.definitions.iter().find(|tool| same(&tool.name)) {
                    let argv: Vec<String> = tool.command.iter().map(|part| shown(part)).collect();
                    file.does = argv.join(" ");
                }
            }
            Kind::Profile => {
                if let Some(profile) = profiles.profiles.iter().find(|other| same(&other.name)) {
                    let mode = profile.permission_mode;
                    file.guarded = mode == Some(PermissionMode::FullAccess);
                    file.does = mode.map_or_else(
                        || "no permission mode".to_owned(),
                        |mode| format!("permission mode {}", mode.as_str().replace('_', "-")),
                    );
                }
            }
        }
    }
    files
}

/// What the user approved of the tools and agent profiles of a workspace.
pub struct Files {
    trusted: bool,
    approved: Option<SortedMap<String, String>>,
}

impl Files {
    /// Reads what was approved for a workspace.
    pub fn load(paths: &Paths, workspace: &Utf8Path) -> Result<Self> {
        let workspace = canonical_workspace(workspace);
        Ok(Self {
            trusted: TrustStore::load(&paths.trust_file())?.is_trusted(&workspace),
            approved: load(paths)?
                .workspaces
                .remove(workspace.as_str())
                .and_then(|record| record.files),
        })
    }

    /// Whether the project is approved at all.
    pub fn trusted(&self) -> bool {
        self.trusted
    }

    /// What the approval says of one file, by its name and its text.
    pub fn approval(&self, kind: Kind, name: &str, text: &str) -> Approval {
        self.of(kind, name, &digest(text.as_bytes()))
    }

    fn of(&self, kind: Kind, name: &str, digest: &str) -> Approval {
        if !self.trusted {
            return Approval::None;
        }
        let Some(approved) = &self.approved else {
            return Approval::Unrecorded;
        };
        match approved.get(&file_key(kind, name)) {
            None => Approval::Added,
            Some(known) if known == digest => Approval::Approved,
            Some(_) => Approval::Changed,
        }
    }

    /// The files that are left out until the user approves them.
    fn held<'a>(&self, brought: &'a [Brought]) -> Vec<(&'a Brought, Approval)> {
        brought
            .iter()
            .map(|file| (file, self.of(file.kind, &file.name, &file.digest)))
            .filter(|(file, approval)| match approval {
                Approval::Approved => false,
                Approval::None | Approval::Unrecorded => file.guarded,
                Approval::Added | Approval::Changed => true,
            })
            .collect()
    }

    /// The files left out, one line each, for the user to review.
    pub fn held_lines(&self, brought: &[Brought]) -> Vec<String> {
        self.held(brought)
            .into_iter()
            .map(|(file, approval)| {
                format!(
                    "  {}: {}{}",
                    visible(&file_key(file.kind, &file.name)),
                    file.does,
                    mark(approval)
                )
            })
            .collect()
    }

    /// The line a run in an approved project says about the files it leaves out.
    pub fn notice(&self, workspace: &Utf8Path) -> Option<String> {
        if !self.trusted {
            return None;
        }
        let brought = brought(workspace);
        let held: Vec<String> = self
            .held(&brought)
            .into_iter()
            .map(|(file, approval)| visible(&file_key(file.kind, &file.name)) + mark(approval))
            .collect();
        if held.is_empty() {
            return None;
        }
        let why = if self.approved.is_some() {
            "these came or changed after you approved the project and are left out"
        } else {
            "the project was approved before Rune recorded its tools and agent profiles, so \
             these are left out"
        };
        Some(format!(
            "{why}: {}; review them with rune projects status, then run rune projects approve",
            held.join(", ")
        ))
    }
}

/// The MCP servers a project declares that are not approved as they are now, one
/// line each, for the user to review. `entries` are the declarations as written,
/// so a variable shows as its name.
pub fn held_servers(
    paths: &Paths,
    workspace: &Utf8Path,
    entries: &SortedMap<String, serde_json::Value>,
) -> Result<Vec<String>> {
    let approvals = load(paths)?;
    Ok(entries
        .iter()
        .filter(|(name, entry)| {
            !approvals.server_approved(workspace, name, &definition_digest(entry))
        })
        .map(|(name, entry)| {
            let text = |key: &str| entry.get(key).and_then(serde_json::Value::as_str);
            let starts = text("url").map_or_else(
                || {
                    let arguments = entry.get("args").and_then(serde_json::Value::as_array);
                    text("command")
                        .into_iter()
                        .chain(
                            arguments
                                .into_iter()
                                .flatten()
                                .filter_map(|part| part.as_str()),
                        )
                        .map(shown)
                        .collect::<Vec<_>>()
                        .join(" ")
                },
                visible,
            );
            let changed = approvals.server_recorded(workspace, name);
            let approval = if changed {
                Approval::Changed
            } else {
                Approval::None
            };
            format!("  {}: {starts}{}", visible(name), mark(approval))
        })
        .collect())
}

const fn mark(approval: Approval) -> &'static str {
    match approval {
        Approval::Added => " (new)",
        Approval::Changed => " (changed)",
        Approval::None | Approval::Approved | Approval::Unrecorded => "",
    }
}

/// The project hooks file of a workspace, as read.
pub enum ProjectHooks {
    /// No file, or one that defines no hooks.
    None,
    /// A file that cannot be used; none of its hooks run.
    Malformed(Diagnostic),
    /// The hooks of a usable file and the digest of its exact bytes.
    Present { digest: String, hooks: Vec<Hook> },
}

impl ProjectHooks {
    /// Reads `<workspace>/.rune/hooks.toml`.
    pub fn read(workspace: &Utf8Path) -> Self {
        match rune_core::config::read_project_hooks(&workspace.join(HOOKS_FILE)) {
            Ok(Some((_, hooks))) if hooks.is_empty() => Self::None,
            Ok(Some((text, hooks))) => Self::Present {
                digest: digest(text.as_bytes()),
                hooks,
            },
            Ok(None) => Self::None,
            Err(diagnostic) => Self::Malformed(diagnostic),
        }
    }
}

/// Says why a hooks file was ignored, in one line.
pub fn ignored(diagnostic: &Diagnostic) -> String {
    format!("{HOOKS_FILE} was ignored: {}", diagnostic.message)
}

/// What a run takes from the project hooks file.
pub struct Loaded {
    /// Approved hooks, to run after the user's hooks of the same event.
    pub hooks: Vec<Hook>,
    /// Whether the file has hooks that are not approved and will not run.
    pub unapproved: bool,
    /// Why the file was ignored, when it was.
    pub problem: Option<String>,
}

impl Loaded {
    /// What to tell the user about hooks that do not run.
    pub fn warnings(&self) -> Vec<String> {
        self.problem
            .iter()
            .cloned()
            .chain(self.unapproved.then(|| {
                "project hooks in .rune/hooks.toml are not approved and will not run; review them with rune projects status".to_owned()
            }))
            .collect()
    }
}

/// Reads the project hooks of a workspace and keeps only approved ones.
pub fn session_hooks(paths: &Paths, workspace: &Utf8Path) -> Result<Loaded> {
    let mut loaded = Loaded {
        hooks: Vec::new(),
        unapproved: false,
        problem: None,
    };
    match ProjectHooks::read(workspace) {
        ProjectHooks::None => {}
        ProjectHooks::Malformed(diagnostic) => loaded.problem = Some(ignored(&diagnostic)),
        ProjectHooks::Present { digest, hooks } => {
            if load(paths)?.hooks_approved(workspace, &digest) {
                loaded.hooks = hooks;
            } else {
                loaded.unapproved = true;
            }
        }
    }
    Ok(loaded)
}

/// One hook as the user reviews it: `  {event} {name}: {argv}`.
pub fn hook_line(hook: &Hook) -> String {
    let argv: Vec<String> = hook.argv.iter().map(|argument| shown(argument)).collect();
    format!(
        "  {} {}: {}",
        hook.event.name(),
        visible(&hook.name),
        argv.join(" ")
    )
}

/// An argument, quoted when it holds a space or anything that would make the
/// line read as something other than the exact command.
fn shown(argument: &str) -> String {
    if argument.is_empty()
        || argument
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '"' || c == '\\')
    {
        format!("{argument:?}")
    } else {
        argument.to_owned()
    }
}

/// Text with control characters escaped, so a name cannot redraw the line.
fn visible(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() {
                c.escape_default().to_string()
            } else {
                c.to_string()
            }
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, Paths, Utf8PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8");
        let paths = Paths {
            config_root: root.join("config"),
            state_root: root.join("state"),
            data_root: root.join("data"),
        };
        let workspace = root.join("work");
        std::fs::create_dir_all(workspace.join(".rune")).expect("workspace");
        (dir, paths, workspace)
    }

    fn write_hooks(workspace: &Utf8Path, argument: &str) {
        std::fs::write(
            workspace.join(HOOKS_FILE),
            format!(
                "[[hooks]]\nevent = 'turn_end'\nname = 'lint'\nargv = ['/bin/sh', '{argument}']\n"
            ),
        )
        .expect("hooks file");
    }

    fn present(workspace: &Utf8Path) -> (String, Vec<Hook>) {
        match ProjectHooks::read(workspace) {
            ProjectHooks::Present { digest, hooks } => (digest, hooks),
            _ => panic!("expected a usable hooks file"),
        }
    }

    #[test]
    fn a_server_definition_digest_ignores_key_order_but_not_values() {
        let one =
            serde_json::json!({"command": "node", "args": ["a.js"], "env": {"B": "1", "A": "2"}});
        let reordered =
            serde_json::json!({"env": {"A": "2", "B": "1"}, "args": ["a.js"], "command": "node"});
        let changed =
            serde_json::json!({"command": "node", "args": ["b.js"], "env": {"A": "2", "B": "1"}});
        assert_eq!(definition_digest(&one), definition_digest(&reordered));
        assert_ne!(definition_digest(&one), definition_digest(&changed));

        let (_dir, _paths, workspace) = fixture();
        let mut approvals = Approvals::default();
        approvals.approve_servers(
            &workspace,
            SortedMap::from([("db".to_owned(), definition_digest(&one))]),
        );
        assert!(approvals.server_approved(&workspace, "db", &definition_digest(&reordered)));
        assert!(!approvals.server_approved(&workspace, "db", &definition_digest(&changed)));
        assert!(!approvals.server_approved(&workspace, "other", &definition_digest(&one)));
    }

    #[test]
    fn a_changed_file_needs_approval_again() {
        let (_dir, paths, workspace) = fixture();
        write_hooks(&workspace, "lint.sh");
        let (first, hooks) = present(&workspace);
        assert!(hooks.iter().all(|hook| hook.project));
        let mut approvals = load(&paths).expect("load");
        assert!(!approvals.hooks_approved(&workspace, &first));
        approvals.approve_hooks(&workspace, &first);
        approvals.save(&paths).expect("save");

        let loaded = session_hooks(&paths, &workspace).expect("hooks");
        assert_eq!(loaded.hooks.len(), 1);
        assert!(!loaded.unapproved);

        write_hooks(&workspace, "lint2.sh");
        let (second, _) = present(&workspace);
        assert_ne!(first, second);
        assert!(
            !load(&paths)
                .expect("load")
                .hooks_approved(&workspace, &second)
        );
        let loaded = session_hooks(&paths, &workspace).expect("hooks");
        assert!(loaded.hooks.is_empty());
        assert!(loaded.unapproved);
    }

    #[test]
    fn reset_clears_hook_approval() {
        let (_dir, paths, workspace) = fixture();
        write_hooks(&workspace, "lint.sh");
        let (digest, _) = present(&workspace);
        let mut approvals = load(&paths).expect("load");
        approvals.approve_hooks(&workspace, &digest);
        approvals.approve_rules(&workspace, "abc");
        approvals.save(&paths).expect("save");

        let saved = std::fs::read_to_string(approvals_file(&paths)).expect("saved");
        let value: serde_json::Value = serde_json::from_str(&saved).expect("JSON");
        let record = &value[canonical_workspace(&workspace).as_str()];
        assert_eq!(record["hooks"], digest.as_str());
        assert_eq!(record["rules"], "abc");

        let mut approvals = load(&paths).expect("load");
        assert!(approvals.hooks_approved(&workspace, &digest));
        assert!(approvals.rules_approved(&workspace, "abc"));
        approvals.reset(&workspace);
        approvals.save(&paths).expect("save");
        let approvals = load(&paths).expect("load");
        assert!(!approvals.hooks_approved(&workspace, &digest));
        assert!(!approvals.rules_approved(&workspace, "abc"));
    }

    #[test]
    fn a_malformed_hooks_file_runs_nothing() {
        let (_dir, paths, workspace) = fixture();
        std::fs::write(workspace.join(HOOKS_FILE), "extra = 1\n").expect("hooks file");
        let loaded = session_hooks(&paths, &workspace).expect("hooks");
        assert!(loaded.hooks.is_empty());
        assert!(!loaded.unapproved);
        let problem = loaded.problem.expect("problem");
        assert!(
            problem.starts_with(".rune/hooks.toml was ignored: "),
            "{problem}"
        );
    }

    #[test]
    fn hook_lines_quote_arguments_with_spaces() {
        let (_dir, _paths, workspace) = fixture();
        std::fs::write(
            workspace.join(HOOKS_FILE),
            "[[hooks]]\nevent = 'pre_tool'\nname = 'guard'\nargv = ['/bin/sh', '-c', 'echo hi']\n",
        )
        .expect("hooks file");
        let (_, hooks) = present(&workspace);
        assert_eq!(
            hook_line(&hooks[0]),
            "  pre_tool guard: /bin/sh -c \"echo hi\""
        );
    }
}

//! The working copy a child that changes files works in: how its calls run
//! there, how the parent's rules apply to them, and how the changes get into
//! the project.

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use camino::{Utf8Path, Utf8PathBuf};
use rune_agent::verify::is_test_path;
use rune_core::error::Result;
use rune_core::paths::{Paths, plain_spelling};
use rune_policy::Outcome;
use rune_session::shadow::ChangeKind;
use rune_session::work_copy::{Copies, PROJECT_VERSIONS, Return, Returned, WorkCopy};
use rune_tools::changes::Changes;
use rune_tools::{ExecutionContext, Registry, ToolOutput};
use serde_json::Value;

use rune_agent::Host;

use super::Home;

/// The tools that change files, which only a child with a copy is offered.
/// A tool that acts on the project by itself, such as an MCP server's, is not
/// one of them.
pub const WRITERS: &[&str] = &[
    "write_file",
    "edit_file",
    "apply_patch",
    "rename_file",
    "create_directory",
    "shell",
];
/// Arguments of the built-in tools that hold a path.
const PATHS: &[&str] = &["path", "new_path", "cwd"];
/// Most files named in what the parent is told.
const NAMED: usize = 20;
/// Largest file whose change is shown.
const SHOWN_BYTES: u64 = 256 * 1024;

/// What the parent is told of a child that committed, and may name a commit.
const COMMITS_LOST: &str = "Its commits were made in its copy and are gone with it: nothing is \
     committed in the project.";

/// Undo as it stands for a command in a copy: what the command destroys is
/// still in the project, and is secured there before the changes come back.
pub struct InCopy;

impl crate::auto_review::Keeper for InCopy {
    fn keep(&self, _files: &[String], _command: &str) -> std::result::Result<(), String> {
        Ok(())
    }
}

/// What became of a child's changes.
#[derive(Debug, Default)]
pub struct Settled {
    /// What the parent is told of it; empty when the child changed nothing.
    pub note: String,
    /// The files that are changed in the project now.
    pub changes: Option<Box<Changes>>,
    /// Those changes, for a person to see.
    pub diff: Option<String>,
    /// Whether changes that should have come back did not.
    pub failed: bool,
}

/// The workspace in the copy and the one it stands for.
struct Place {
    workspace: Utf8PathBuf,
    project: Utf8PathBuf,
}

/// A child's working copy with the tools it uses there.
pub struct ChildCopy {
    copy: WorkCopy,
    place: Place,
    /// A shell of its own, so commands it leaves running end with it.
    tools: Registry,
}

impl ChildCopy {
    /// Copies the project for the child called `name`, to the place an earlier
    /// copy of its had.
    pub fn make(
        paths: &Paths,
        parent: &dyn Host,
        name: &str,
        place: Option<&str>,
        check: &(dyn Fn() -> Result<()> + Sync),
    ) -> Result<Self> {
        let project = parent.context().workspace().to_owned();
        let copy = Copies::new(paths).make(&project, name, place, check)?;
        let mut tools = Registry::new();
        tools.insert(Box::new(rune_tools::shell::Shell::new(&parent.limits())))?;
        Ok(Self {
            place: Place {
                workspace: copy.workspace(),
                project: plain(&project),
            },
            copy,
            tools,
        })
    }

    /// Where the copy is, for a later one of the same child.
    pub fn place(&self) -> &str {
        self.copy.place()
    }

    /// Brings a copy with unfinished work up to the project as it is now.
    /// Returns what the child has to know of it.
    pub fn catch_up(&mut self, parent: &dyn Host) -> Result<String> {
        let both = self
            .copy
            .catch_up(&|file| parent.decide_quietly("read_file", Some(file)) == Outcome::Deny)?;
        if both.is_empty() {
            return Ok(String::new());
        }
        Ok(format!(
            "The project changed files that you changed too: {}. The project's version of each is \
             under {PROJECT_VERSIONS}/, or it was deleted. Make your files hold both changes; they \
             will replace the project's.",
            listed(both.iter().map(String::as_str))
        ))
    }

    /// What the child is told of where it works.
    pub fn brief(&self) -> String {
        let mut brief = format!(
            "You work in your own copy of the project at {}. It is the project as it was when \
             you started, uncommitted work included. Change files only there and name them by \
             relative paths. When you finish, the files you changed are brought back to {} \
             together, so do not copy anything there yourself. Commits stay in the copy and are \
             lost with it; only the files come back, so do not commit. Files git ignores, such as \
             installed packages and build output, and private files of the user are not in the \
             copy and do not come back.",
            self.place.workspace, self.place.project
        );
        if !self.copy.left_out().is_empty() {
            brief.push_str(" These could not be copied: ");
            brief.push_str(&listed(self.copy.left_out().iter().map(String::as_str)));
            brief.push('.');
        }
        brief
    }

    /// The parent's context, turned to the copy. `stop` ends the child alone.
    pub fn context(&self, parent: ExecutionContext, stop: Arc<AtomicBool>) -> ExecutionContext {
        let network = parent.network || parent.external_access;
        let mut context = parent
            .also_cancelled_by(stop)
            .with_network(network)
            .with_external_access(false);
        context.workspace.clone_from(&self.place.workspace);
        // The parent's own screen shows its commands, not the child's.
        context.live_tail = None;
        context.read_roots = context.additional_roots.clone();
        context.read_roots.extend_from_slice(self.copy.objects());
        context
    }

    /// The context a call to `name` runs in. Folders added to the session can
    /// be read, but only the copy can be changed.
    fn confined(name: &str, context: &ExecutionContext) -> ExecutionContext {
        let mut context = context.fork();
        if WRITERS.contains(&name) {
            context.additional_roots.clear();
        }
        context
    }

    /// Runs one call that was allowed.
    pub fn run(
        &self,
        home: &dyn Home,
        registry: &Registry,
        name: &str,
        arguments: &Value,
        context: &ExecutionContext,
    ) -> Result<ToolOutput> {
        let tools = if self.tools.contains(name) {
            &self.tools
        } else {
            registry
        };
        home.run_in_copy(
            tools,
            name,
            &self.place.relative_arguments(arguments),
            &Self::confined(name, context),
        )
    }

    /// Decides a call through the parent, with the paths it names given as the
    /// project's own, so a rule about a project path means the same here.
    pub fn decide(
        &self,
        parent: &dyn Host,
        name: &str,
        target: Option<&str>,
        arguments: &Value,
        decide: impl FnOnce(Option<&str>, &Value) -> (Outcome, String),
    ) -> (Outcome, String) {
        let refused = |rule: &str| {
            (
                Outcome::Deny,
                format!("the project's rules refuse it: {rule}"),
            )
        };
        if name == "shell" {
            // Rules are about the command's text, which may name the copy.
            if let Some(command) = target
                && let Some(in_project) = self.place.command_in_project(command)
                && parent.decide_quietly(name, Some(&in_project)) == Outcome::Deny
            {
                return refused(&in_project);
            }
            return decide(target, &self.place.relative_arguments(arguments));
        }
        let shown = target.map(|target| {
            self.place
                .relative(target)
                .unwrap_or_else(|| target.to_owned())
        });
        // A link made in the copy leads somewhere the rules know by its own name.
        if let Some(shown) = &shown
            && let Some(real) = self.place.leads_to(shown)
            && real != *shown
            && parent.decide_quietly(name, Some(&real)) == Outcome::Deny
        {
            return refused(&real);
        }
        decide(shown.as_deref(), &self.place.relative_arguments(arguments))
    }

    /// Ends the child's commands and settles what it changed. `completed` says
    /// whether it did what it was asked; if not, nothing is brought back.
    ///
    /// Returns the copy when it still holds work.
    pub fn settle(
        self,
        parent: &dyn Host,
        home: &dyn Home,
        name: &str,
        completed: bool,
    ) -> (Settled, Option<Self>) {
        self.tools.shutdown();
        let changes = match self.copy.changes() {
            Ok(changes) if changes.is_empty() => {
                let mut settled = Settled::default();
                if self.copy.has_commits() {
                    settled.note = format!("It changed no file. {COMMITS_LOST}");
                }
                let _ = self.copy.discard();
                return (settled, None);
            }
            Ok(changes) => changes,
            Err(error) => {
                let note = format!(
                    "Its working copy could not be compared with the project ({}), so nothing was \
                     brought back. It is kept in {}.",
                    error.message(),
                    self.copy.keep()
                );
                return self.kept(note, true);
            }
        };
        let names: Vec<String> = changes
            .iter()
            .map(|change| self.copy.name(change))
            .collect();
        let files = listed(names.iter().map(String::as_str));
        if !completed {
            let note = format!(
                "Its changes were not brought back. {}: {files}. They are kept in {}; continue it \
                 to finish them.",
                counted(names.len()),
                self.copy.keep()
            );
            return self.kept(note, false);
        }
        let returned = self.copy.bring_back(
            &changes,
            &mut |file| {
                ["write_file", "edit_file"]
                    .iter()
                    .any(|tool| parent.decide_quietly(tool, Some(file)) == Outcome::Deny)
            },
            &mut |existing| home.before_changes(name, existing, &names),
        );
        let why = match returned {
            Ok(Return::Done(done)) => {
                home.after_changes(&names);
                let mut settled = brought(&done);
                if self.copy.has_commits() {
                    settled.note.push(' ');
                    settled.note.push_str(COMMITS_LOST);
                }
                let _ = self.copy.discard();
                return (settled, None);
            }
            Ok(Return::Refused { reason, files }) => {
                format!("{reason}: {}", listed(files.iter().map(String::as_str)))
            }
            Err(error) => error.message().to_owned(),
        };
        let note = format!(
            "Nothing was brought back to the project: {why}. The child's version ({files}) is kept \
             in {}; continue it to settle this.",
            self.copy.keep()
        );
        self.kept(note, true)
    }

    fn kept(self, note: String, failed: bool) -> (Settled, Option<Self>) {
        let settled = Settled {
            note,
            failed,
            ..Settled::default()
        };
        (settled, Some(self))
    }
}

impl Place {
    /// `path` relative to the workspace, when it is an absolute path into the
    /// copy or into the project it stands for.
    fn relative(&self, path: &str) -> Option<String> {
        let path = Utf8Path::new(path);
        if !path.is_absolute() {
            return None;
        }
        let inside = |path: &Utf8Path| {
            let path = plain(path);
            let roots = [&self.workspace, &self.project];
            roots.into_iter().find_map(|root| under(root, &path))
        };
        // The project may be named by a link that leads to it.
        inside(path).or_else(|| inside(&rune_core::paths::real_path(path)?))
    }

    fn relative_arguments(&self, arguments: &Value) -> Value {
        let mut arguments = arguments.clone();
        if let Some(object) = arguments.as_object_mut() {
            for key in PATHS {
                if let Some(value) = object.get_mut(*key)
                    && let Some(relative) = value.as_str().and_then(|path| self.relative(path))
                {
                    *value = Value::String(relative);
                }
            }
        }
        arguments
    }

    /// Where a path really leads: relative to the workspace when that is in the
    /// copy, absolute otherwise.
    fn leads_to(&self, path: &str) -> Option<String> {
        let spelled = self.workspace.join(path);
        let (found, real) = spelled
            .ancestors()
            .find_map(|folder| Some((folder, folder.canonicalize_utf8().ok()?)))?;
        let rest = spelled.strip_prefix(found).ok()?;
        let real = if rest.as_str().is_empty() {
            plain(&real)
        } else {
            plain(&real).join(rest)
        };
        Some(
            self.relative(real.as_str())
                .unwrap_or_else(|| real.into_string()),
        )
    }

    /// The command with the copy's folder replaced by the project's, when it
    /// names the copy.
    fn command_in_project(&self, command: &str) -> Option<String> {
        let mut text = command.to_owned();
        let as_is: fn(&str) -> String = str::to_owned;
        for spell in [as_is, slashes, git_bash] {
            text = text.replace(
                &spell(self.workspace.as_str()),
                &spell(self.project.as_str()),
            );
        }
        (text != command).then_some(text)
    }
}

/// What the parent and the person are told of changes that came back.
fn brought(done: &[Returned]) -> Settled {
    let text = |path: &Option<Utf8PathBuf>| {
        let Some(path) = path else {
            return Some(String::new());
        };
        let meta = std::fs::symlink_metadata(path).ok()?;
        (meta.is_file() && meta.len() <= SHOWN_BYTES)
            .then(|| std::fs::read_to_string(path).ok())
            .flatten()
    };
    let mut changes = Changes::default();
    let mut previews = Vec::new();
    let mut names = Vec::new();
    for one in done {
        let (old, new) = (text(&one.old), text(&one.new));
        if is_test_path(&one.path) && one.old.is_some() {
            let kept = old.as_ref().zip(new.as_ref()).is_some_and(|(old, new)| {
                let mut new = new.lines();
                old.lines().all(|line| new.any(|other| other == line))
            });
            if !kept {
                changes.rewritten.push(one.path.clone());
            }
        }
        if let (Some(old), Some(new)) = (old, new)
            && previews.len() < NAMED
        {
            let preview = rune_tools::mutation::preview_between(&old, &new);
            previews.extend(rune_tools::mutation::shown_diff(&preview));
        }
        names.push(match one.kind {
            ChangeKind::Added => format!("{} (new)", one.path),
            ChangeKind::Deleted => format!("{} (deleted)", one.path),
            ChangeKind::Modified | ChangeKind::Kept | ChangeKind::Repository | ChangeKind::Link => {
                one.path.clone()
            }
        });
        changes.files.push(one.path.clone());
    }
    Settled {
        note: format!(
            "Its changes are in the project now. {}: {}.",
            counted(done.len()),
            listed(names.iter().map(String::as_str))
        ),
        changes: Some(Box::new(changes)),
        diff: (!previews.is_empty()).then(|| previews.join("\n\n")),
        failed: false,
    }
}

fn counted(files: usize) -> String {
    format!("{files} file{}", if files == 1 { "" } else { "s" })
}

/// The first names, and how many more there are.
fn listed<'a>(names: impl ExactSizeIterator<Item = &'a str>) -> String {
    let more = names.len().saturating_sub(NAMED);
    let mut text = names.take(NAMED).collect::<Vec<_>>().join(", ");
    if more > 0 {
        let _ = write!(text, " and {more} more");
    }
    text
}

/// A path without the prefix a resolved one has on Windows.
fn plain(path: &Utf8Path) -> Utf8PathBuf {
    plain_spelling(path.as_str()).map_or_else(|| path.to_owned(), Utf8PathBuf::from)
}

/// `path` relative to `root`, with `/` between its parts, when it is in there.
fn under(root: &Utf8Path, path: &Utf8Path) -> Option<String> {
    let mut parts = path.components();
    for part in root.components() {
        let other = parts.next()?;
        let same = if cfg!(any(windows, target_os = "macos")) {
            other.as_str().eq_ignore_ascii_case(part.as_str())
        } else {
            other == part
        };
        if !same {
            return None;
        }
    }
    let rest: Vec<&str> = parts.map(|part| part.as_str()).collect();
    Some(if rest.is_empty() {
        ".".to_owned()
    } else {
        rest.join("/")
    })
}

fn slashes(path: &str) -> String {
    path.replace('\\', "/")
}

/// `C:\a` as Git Bash spells it, `/c/a`.
fn git_bash(path: &str) -> String {
    let path = slashes(path);
    match path.split_once(":/") {
        Some((drive, rest)) if drive.len() == 1 => {
            format!("/{}/{rest}", drive.to_ascii_lowercase())
        }
        _ => path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_into_the_copy_and_the_project_are_the_same_relative_path() {
        let (copy, project) = if cfg!(windows) {
            (r"C:\data\copies\1a2b\files\sub", r"C:\Work\app\sub")
        } else {
            ("/data/copies/1a2b/files/sub", "/work/app/sub")
        };
        let place = Place {
            workspace: copy.into(),
            project: project.into(),
        };
        for root in [copy, project] {
            let inside = format!("{root}/src/a.rs");
            assert_eq!(place.relative(&inside).as_deref(), Some("src/a.rs"));
            assert_eq!(place.relative(root).as_deref(), Some("."));
            assert_eq!(place.relative(&format!("{root}-other/a.rs")), None);
        }
        assert_eq!(place.relative("src/a.rs"), None);
        let arguments = serde_json::json!({
            "path": format!("{copy}/a.rs"), "cwd": project, "content": copy,
        });
        assert_eq!(
            place.relative_arguments(&arguments),
            serde_json::json!({"path": "a.rs", "cwd": ".", "content": copy})
        );
        // A rule about a command that names the project covers the copy too.
        for spell in [slashes, git_bash] {
            assert_eq!(
                place.command_in_project(&format!("cat '{}/key'", spell(copy))),
                Some(format!("cat '{}/key'", spell(project)))
            );
        }
        assert_eq!(place.command_in_project("cat key"), None);
    }

    #[test]
    fn many_files_are_named_up_to_a_limit() {
        let names: Vec<String> = (0..23).map(|index| format!("f{index}")).collect();
        let text = listed(names.iter().map(String::as_str));
        assert!(text.starts_with("f0, f1, "), "{text}");
        assert!(text.ends_with("f19 and 3 more"), "{text}");
    }
}

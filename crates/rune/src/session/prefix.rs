//! What every request begins with, and what is told to the model instead of
//! changing it.
//!
//! The instructions stay the same bytes for as long as they can, because the
//! provider has them in its cache. A change since then goes out as one line with
//! the next message.

use std::sync::Mutex;

use camino::Utf8PathBuf;
use rune_agent::turn::Host;
use rune_core::id::SessionId;
use rune_core::paths::Paths;

use super::{SessionHost, lock_value, tool_names};
use crate::live_prompt::{Opening, Place, Writes};

/// What every request begins with, and what is still to be told.
#[derive(Default)]
pub(super) struct Prefix {
    /// The cache routing key of every request of this session, taken from
    /// the first request's prefix.
    pub(super) cache_key: Mutex<Option<String>>,
    /// The instructions with the repository map, rebuilt only at a checkpoint or
    /// on `/reload`, and what they were built from.
    pub(super) opening: Opening,
    /// The objective written into the instructions, fixed with them.
    pub(super) objective: Mutex<FrozenObjective>,
    /// Changes the model has not been told about yet, in the order they happened.
    pub(super) updates: Mutex<Vec<PendingUpdate>>,
    /// The profile text written into the instructions, fixed with them: a
    /// profile chosen later reaches the model as an update, and is written
    /// here at the next rebuild.
    pub(super) agent: Mutex<Option<String>>,
}

impl Prefix {
    /// Begins with `opening`, and with the text of the profile chosen at the start.
    pub(super) fn new(opening: Opening, agent: Option<String>) -> Self {
        Self {
            opening,
            agent: Mutex::new(agent),
            ..Self::default()
        }
    }
}

impl SessionHost {
    /// Where the instructions are read from.
    pub(super) fn place(&self) -> Place<'_> {
        Place {
            workspace: self.context.workspace(),
            limits: &self.limits,
            experiments: self.permission_settings.experiments,
            reads_files: self.permission_settings.context,
        }
    }

    /// Queues a line telling the model about a change.
    pub(super) fn queue_update(&self, line: String) {
        queue(&self.prefix.updates, PendingUpdate::other(line));
    }

    /// Takes every queued line, oldest first.
    pub(super) fn take_updates(&self) -> Vec<String> {
        std::mem::take(&mut *lock_value(&self.prefix.updates))
            .into_iter()
            .map(|update| update.line)
            .collect()
    }

    /// Queues a line for each instruction file that changed on disk.
    pub(super) fn watch_instruction_files(&self) {
        let workspace = self.context.workspace().to_owned();
        for (path, line) in self.prefix.opening.watched().file_changes(&workspace) {
            queue(&self.prefix.updates, PendingUpdate::file(path, line));
        }
    }

    /// Queues lines for everything a new prompt should hear about.
    pub(super) fn watch_before_prompt(&self) {
        self.watch_instruction_files();
        // What ended while nobody asked is told with the next message, not only with
        // the result of the next call, which may never come.
        if let Some(shell) = self.registry.get("shell") {
            for line in shell.notices(&self.context) {
                self.queue_update(line);
            }
        }
        let Some(paths) = &self.usage_paths else {
            return;
        };
        let workspace = self.context.workspace().to_owned();
        let mut watched = self.prefix.opening.watched();
        for line in watched.skill_changes(&workspace, &paths.config_root) {
            queue(&self.prefix.updates, PendingUpdate::skill(line));
        }
        if let Some(line) = watched.test_command_change(&workspace) {
            queue(&self.prefix.updates, PendingUpdate::other(line));
        }
    }

    /// The overlay id of the current model's family.
    pub(super) fn overlay_id(&self) -> &'static str {
        self.compat.resolve(&self.model_name()).1.prompt_overlay
    }

    /// Re-derives the instructions, the map and the objective from what is
    /// on disk now, and drops queued news they already carry.
    pub(super) fn rebuild_prefix(&self) {
        *lock_value(&self.prefix.objective) = FrozenObjective::Unread;
        *lock_value(&self.prefix.agent) = lock_value(&self.agent)
            .as_ref()
            .and_then(crate::agent_profiles::instructions_block);
        let Some(paths) = &self.usage_paths else {
            self.prefix.opening.map_again();
            return;
        };
        self.prefix.opening.write(
            self.place(),
            &Writes {
                config_root: &paths.config_root,
                refusals: crate::permissions::refusals(&self.permission_settings).as_deref(),
                tools: &tool_names(&self.tools),
                overlay: self.overlay_id(),
            },
        );
        lock_value(&self.prefix.updates)
            .retain(|update| matches!(update.kind, UpdateKind::Other | UpdateKind::Files));
        self.save_prefix();
    }

    /// Leaves what the conversation that ends was still to be told, and its plan.
    /// A `branch` of it still hears of files that were put back.
    pub(super) fn leave_conversation(&self, branch: bool) {
        lock_value(&self.prefix.updates)
            .retain(|update| branch && update.kind == UpdateKind::Files);
        *lock_value(&self.plan_block.update) = None;
    }

    /// Opens with the bytes the saved session `id` opened with, so that the
    /// provider's cached prefix still applies and what changed on disk since is
    /// told in the next message; with new ones when those no longer fit.
    pub(super) fn reopen_prefix(&self, paths: &Paths, id: &SessionId) {
        let saved = crate::session_prefix::load(paths, id).filter(|saved| {
            saved.fits(self.provider_name(), &self.model(), |_| true) && saved.tools == self.tools
        });
        let Some(saved) = saved else {
            self.rebuild_prefix();
            return;
        };
        *lock_value(&self.prefix.cache_key) = None;
        *lock_value(&self.prefix.objective) = FrozenObjective::Unread;
        *lock_value(&self.prefix.agent) = lock_value(&self.agent)
            .as_ref()
            .and_then(crate::agent_profiles::instructions_block);
        self.prefix.opening.go_on_with(saved);
    }

    /// Saves the prefix this session's requests open with, so a resume with
    /// the same model sends the same bytes. A failure only costs the cache.
    pub(super) fn save_prefix(&self) {
        let (Some(paths), Some(recorder)) = (&self.usage_paths, &self.recorder) else {
            return;
        };
        let id = lock_value(recorder).id();
        let prefix = self.prefix.opening.saved(
            self.place(),
            self.permission_settings.provider.as_str(),
            &self.model(),
            self.tools.clone(),
        );
        if let Err(err) = crate::session_prefix::save(paths, &id, &prefix) {
            self.draw_notice(&format!("the session prefix was not saved: {err}"));
        }
    }
}

/// The objective the instructions carry, read once per prefix.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub(super) enum FrozenObjective {
    /// Not read since the prefix was last rebuilt.
    #[default]
    Unread,
    /// Read, and fixed until the next rebuild.
    Fixed(Option<String>),
}

/// What a queued update is about, so a rebuild can drop the ones it covers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum UpdateKind {
    /// An instruction file, keyed by its path.
    Instructions,
    /// The skill catalog.
    Skills,
    /// Files that an undo or a rewind put back.
    Files,
    /// Anything else.
    Other,
}

/// One line the model has not been told yet.
#[derive(Clone, Debug)]
pub(super) struct PendingUpdate {
    kind: UpdateKind,
    /// For an instruction file, its path: a later change replaces the line.
    path: Option<Utf8PathBuf>,
    line: String,
}

impl PendingUpdate {
    fn other(line: String) -> Self {
        Self {
            kind: UpdateKind::Other,
            path: None,
            line,
        }
    }

    pub(super) fn files(line: String) -> Self {
        Self {
            kind: UpdateKind::Files,
            path: None,
            line,
        }
    }

    fn skill(line: String) -> Self {
        Self {
            kind: UpdateKind::Skills,
            path: None,
            line,
        }
    }

    fn file(path: Utf8PathBuf, line: String) -> Self {
        Self {
            kind: UpdateKind::Instructions,
            path: Some(path),
            line,
        }
    }
}

/// Queues `update`, replacing an earlier line about the same file.
pub(super) fn queue(pending: &Mutex<Vec<PendingUpdate>>, update: PendingUpdate) {
    let mut pending = lock_value(pending);
    if update.path.is_some() {
        pending.retain(|queued| queued.path != update.path);
    }
    pending.push(update);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use camino::Utf8Path;
    use rune_agent::tokens::InstructionSizes;
    use rune_agent::turn::Host;
    use rune_context::prompt;
    use rune_core::budget::BudgetSet;
    use rune_net::message::ToolSpec;
    use rune_tools::contract::ExecutionContext;

    use super::*;
    use crate::context_watch;
    use crate::session::permissions::set_permissions;
    use crate::session::test_support::{appendix_text, test_host};
    use crate::session_log::Recorder;

    #[test]
    fn a_rebuilt_prefix_keeps_the_tool_guidance_of_the_variant() {
        let root = tempfile::tempdir().expect("tempdir");
        let base = Utf8PathBuf::from_path_buf(root.path().to_owned()).expect("utf8");
        let workspace = base.join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let mut host = test_host();
        host.usage_paths = Some(Paths {
            config_root: base.join("config"),
            state_root: base.join("state"),
            data_root: base.join("data"),
        });
        host.context = ExecutionContext::new(workspace);
        host.permission_settings.experiments.prompt = rune_core::experiment::PromptVariant::V2Min;
        host.tools = ["read_file", "apply_patch"]
            .into_iter()
            .map(|name| ToolSpec {
                name: name.to_owned(),
                description: String::new(),
                input_schema: serde_json::json!({"type": "object"}),
            })
            .collect();
        host.rebuild_prefix();
        let instructions = host.instructions();
        let stable = &instructions[..host.stable_instructions_len()];
        assert!(stable.starts_with(prompt::SYSTEM_PROMPT_V2_MIN), "{stable}");
        assert!(
            stable.contains("Using the tools:\n- Search and read with read_file,"),
            "{stable}"
        );
        assert!(
            stable.ends_with("- and + lines, *** End Patch."),
            "{stable}"
        );
    }

    #[test]
    fn a_model_of_another_family_rebuilds_the_notes_and_the_same_family_keeps_them() {
        let root = tempfile::tempdir().expect("tempdir");
        let base = Utf8PathBuf::from_path_buf(root.path().to_owned()).expect("utf8");
        let workspace = base.join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let mut host = test_host();
        host.usage_paths = Some(Paths {
            config_root: base.join("config"),
            state_root: base.join("state"),
            data_root: base.join("data"),
        });
        host.context = ExecutionContext::new(workspace);
        host.permission_settings.experiments.overlay = rune_core::experiment::OverlaySwitch::On;
        host.set_model("deepseek-chat", None, None);
        host.rebuild_prefix();
        let first = host.instructions();
        assert!(first.contains("Never write a tool call as text"), "{first}");

        host.set_model("deepseek-reasoner", None, None);
        assert_eq!(host.instructions(), first);

        host.set_model("claude-sonnet-5-5", None, None);
        let switched = host.instructions();
        let stable = &switched[..host.stable_instructions_len()];
        assert!(
            stable.ends_with("tests the task did not ask for."),
            "{stable}"
        );
        assert!(!switched.contains("Never write a tool call as text"));

        // With no notes adopted, a family change leaves the prefix alone.
        let mut quiet = test_host();
        quiet.usage_paths = host.usage_paths.clone();
        quiet.prefix.opening = Opening::stated("Kept prefix", 0, InstructionSizes::default());
        quiet.set_model("deepseek-chat", None, None);
        quiet.set_model("claude-sonnet-5-5", None, None);
        assert_eq!(quiet.instructions(), "Kept prefix");
    }

    #[test]
    fn the_active_objective_is_in_model_instructions_after_restart() {
        let root = tempfile::tempdir().expect("tempdir");
        let base = Utf8PathBuf::from_path_buf(root.path().to_owned()).expect("utf8");
        let paths = Paths {
            config_root: base.join("config"),
            state_root: base.join("state"),
            data_root: base.join("data"),
        };
        let id = SessionId::generate();
        let recorder = Recorder::create(&paths, &id).expect("create");
        let mut host = test_host();
        host.prefix.opening =
            Opening::stated("Workspace instructions", 0, InstructionSizes::default());
        host.recorder = Some(Arc::new(Mutex::new(recorder)));
        assert_eq!(host.instructions(), "Workspace instructions");
        host.recorder
            .as_ref()
            .expect("recorder")
            .lock()
            .expect("lock")
            .set_objective("Fix café parsing")
            .expect("goal");
        // The prefix is fixed until it is rebuilt, which writes the objective in.
        assert_eq!(host.instructions(), "Workspace instructions");
        host.rebuild_prefix();
        let expected = "Workspace instructions\n\nActive session objective:\nFix café parsing";
        assert_eq!(host.instructions(), expected);
        assert_eq!(host.instructions(), expected);
        host.recorder = None;
        host.recorder = Some(Arc::new(Mutex::new(
            Recorder::open(&paths, &id).expect("restart"),
        )));
        host.rebuild_prefix();
        assert_eq!(host.instructions(), expected);
        host.recorder = None;
        let fresh = Recorder::create(&paths, &SessionId::generate()).expect("new session");
        host.recorder = Some(Arc::new(Mutex::new(fresh)));
        host.rebuild_prefix();
        assert_eq!(host.instructions(), "Workspace instructions");
    }

    #[test]
    fn the_session_reports_its_instruction_sizes() {
        let root = tempfile::tempdir().expect("tempdir");
        let base = Utf8PathBuf::from_path_buf(root.path().to_owned()).expect("utf8");
        let workspace = base.join("work");
        std::fs::create_dir_all(workspace.join(".git")).expect("workspace");
        std::fs::create_dir_all(base.join("config")).expect("config");
        std::fs::write(workspace.join("AGENTS.md"), "A project rule.\n").expect("rules");
        let built = prompt::base_prompt_with(
            &workspace,
            &base.join("config"),
            &BudgetSet::new(),
            &prompt::PromptOptions::default(),
        );
        let mut host = test_host();
        host.prefix.opening = Opening::stated(
            &built.instructions,
            0,
            crate::ask::instruction_sizes(&built),
        );
        let sizes = Host::instruction_sizes(&host);
        assert!(sizes.base >= prompt::SYSTEM_PROMPT.len(), "{sizes:?}");
        assert!(sizes.project > "A project rule.".len(), "{sizes:?}");
        assert_eq!(sizes.map, 0, "{sizes:?}");
    }

    #[test]
    fn setting_a_goal_leaves_the_instructions_unchanged() {
        let root = tempfile::tempdir().expect("tempdir");
        let base = Utf8PathBuf::from_path_buf(root.path().to_owned()).expect("utf8");
        let paths = Paths {
            config_root: base.join("config"),
            state_root: base.join("state"),
            data_root: base.join("data"),
        };
        let recorder = Recorder::create(&paths, &SessionId::generate()).expect("create");
        let mut host = test_host();
        host.prefix.opening =
            Opening::stated("Workspace instructions", 0, InstructionSizes::default());
        host.recorder = Some(Arc::new(Mutex::new(recorder)));
        let before = host.instructions();
        lock_value(host.recorder.as_ref().expect("recorder"))
            .set_objective("Ship it")
            .expect("goal");
        assert_eq!(host.instructions(), before);
    }

    #[test]
    fn a_permission_switch_queues_one_update_line() {
        let host = test_host();
        let reply = set_permissions(&host, Some("full-access"));
        assert!(reply.starts_with("permissions set to"), "{reply}");
        assert_eq!(
            appendix_text(&host).as_deref(),
            Some("<context-update>\nPermission mode is now full-access.\n</context-update>")
        );
        assert_eq!(appendix_text(&host), None);
        assert!(set_permissions(&host, Some("nonsense")).contains("is not a permission mode"));
        assert_eq!(appendix_text(&host), None);
    }

    fn watched_workspace(rules: &str) -> (tempfile::TempDir, Utf8PathBuf, SessionHost) {
        let root = tempfile::tempdir().expect("tempdir");
        let base = Utf8PathBuf::from_path_buf(root.path().to_owned()).expect("utf8");
        let workspace = base.join("work");
        std::fs::create_dir_all(workspace.join(".git")).expect("workspace");
        std::fs::create_dir_all(base.join("config")).expect("config");
        std::fs::write(workspace.join("AGENTS.md"), rules).expect("rules");
        let host = test_host();
        *host.prefix.opening.watched() =
            context_watch::Watched::of(&workspace, &base.join("config"), true);
        (root, workspace, host)
    }

    #[test]
    fn an_edited_instruction_file_is_sent_once_in_full() {
        let (_root, workspace, host) = watched_workspace("Use tabs.\n");
        assert_eq!(appendix_text(&host), None);
        std::fs::write(workspace.join("AGENTS.md"), "Use spaces, four of them.\n").expect("edit");
        let text = appendix_text(&host).expect("an update");
        assert!(
            text.contains("AGENTS.md changed on disk. Its rules are now:"),
            "{text}"
        );
        assert!(text.contains("Use spaces, four of them."), "{text}");
        assert!(!text.contains("Use tabs."), "{text}");
        assert_eq!(appendix_text(&host), None);

        std::fs::remove_file(workspace.join("AGENTS.md")).expect("delete");
        let text = appendix_text(&host).expect("an update");
        assert!(
            text.contains("was deleted; its rules no longer apply."),
            "{text}"
        );
        assert_eq!(appendix_text(&host), None);
    }

    #[test]
    fn a_large_edited_instruction_file_is_named_only() {
        let (_root, workspace, host) = watched_workspace("Short.\n");
        let large = "rule line\n".repeat(1_000);
        std::fs::write(workspace.join("AGENTS.md"), &large).expect("edit");
        let text = appendix_text(&host).expect("an update");
        assert!(
            text.contains("changed on disk; read it before relying on its rules."),
            "{text}"
        );
        assert!(!text.contains("rule line"), "{text}");
    }

    #[test]
    fn two_edits_of_one_file_queue_one_line_with_the_latest_text() {
        let (_root, workspace, host) = watched_workspace("One.\n");
        std::fs::write(workspace.join("AGENTS.md"), "Two two.\n").expect("edit");
        host.watch_instruction_files();
        std::fs::write(workspace.join("AGENTS.md"), "Three three three.\n").expect("edit");
        let text = appendix_text(&host).expect("an update");
        assert_eq!(text.matches("changed on disk").count(), 1, "{text}");
        assert!(text.contains("Three three three."), "{text}");
    }

    #[test]
    fn a_prompt_override_replaces_the_built_in_text() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        std::fs::write(
            root.join(rune_core::paths::names::SYSTEM_PROMPT_FILE),
            "You are a terse reviewer.\n",
        )
        .expect("write");

        let prompt = prompt::base_prompt_with(
            root,
            root,
            &BudgetSet::new(),
            &prompt::PromptOptions::default(),
        );
        // The skills installed for this user may follow the override, so the
        // check is on what the prompt opens with rather than on all of it.
        assert!(
            prompt.instructions.starts_with("You are a terse reviewer."),
            "{}",
            prompt.instructions
        );
        let built_in = prompt::SYSTEM_PROMPT.lines().next().unwrap_or_default();
        assert!(
            !prompt.instructions.contains(built_in),
            "the built-in text was kept alongside the override"
        );
    }

    #[test]
    fn no_override_leaves_the_built_in_text_alone() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let prompt = prompt::base_prompt_with(
            root,
            root,
            &BudgetSet::new(),
            &prompt::PromptOptions::default(),
        );
        assert!(prompt.instructions.starts_with(prompt::SYSTEM_PROMPT));
    }

    #[test]
    fn an_empty_override_file_is_ignored() {
        // A truncated or blanked file would otherwise leave the model with no
        // instructions at all.
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        std::fs::write(
            root.join(rune_core::paths::names::SYSTEM_PROMPT_FILE),
            "   \n\n",
        )
        .expect("write");

        let prompt = prompt::base_prompt_with(
            root,
            root,
            &BudgetSet::new(),
            &prompt::PromptOptions::default(),
        );
        assert!(prompt.instructions.starts_with(prompt::SYSTEM_PROMPT));
    }
}

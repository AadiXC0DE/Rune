//! What a conversation's requests open with, kept as it is until the
//! conversation is compacted, with what changed on disk meanwhile told apart.

use std::sync::{Mutex, MutexGuard, PoisonError};

use camino::{Utf8Path, Utf8PathBuf};
use rune_agent::History;
use rune_agent::tokens::InstructionSizes;
use rune_agent::turn::{self, Appendix, CallResult};
use rune_context::prompt::{MappedInstructions, PromptOptions};
use rune_core::budget::BudgetSet;
use rune_core::config::Settings;
use rune_core::experiment::Experiments;
use rune_core::paths::Paths;
use rune_net::message::ToolSpec;

use crate::context_watch::Watched;
use crate::session_prefix::SavedPrefix;

/// The instructions as built from disk.
struct Built {
    instructions: String,
    /// Leading bytes of the instructions that are the same in every workspace.
    stable_len: usize,
    /// Bytes of each section of `instructions`, without the map.
    sizes: InstructionSizes,
    /// The model family notes they hold.
    overlay: &'static str,
}

/// The opening of a conversation in `rune ask` or an editor.
pub struct LivePrompt {
    workspace: Utf8PathBuf,
    config_root: Utf8PathBuf,
    limits: BudgetSet,
    experiments: Experiments,
    /// The `context` setting: whether instruction files are read.
    reads_files: bool,
    /// What the user's rules refuse, stated in the instructions.
    refusals: Option<String>,
    /// The tools the instructions speak of.
    tools: Vec<String>,
    built: Mutex<Built>,
    /// The instructions with the repository map.
    mapped: MappedInstructions,
    /// The instruction files the prompt was built from, to notice edits.
    watched: Mutex<Watched>,
}

impl LivePrompt {
    /// Builds the opening from the files on disk now.
    pub fn new(
        settings: &Settings,
        paths: &Paths,
        workspace: &Utf8Path,
        limits: &BudgetSet,
        tools: Vec<String>,
        overlay: &'static str,
    ) -> Self {
        let mut prompt = Self {
            workspace: workspace.to_owned(),
            config_root: paths.config_root.clone(),
            limits: limits.clone(),
            experiments: settings.experiments,
            reads_files: settings.context,
            refusals: crate::permissions::refusals(settings),
            tools,
            built: Mutex::new(Built {
                instructions: String::new(),
                stable_len: 0,
                sizes: InstructionSizes::default(),
                overlay,
            }),
            mapped: MappedInstructions::default(),
            watched: Mutex::default(),
        };
        prompt.built = Mutex::new(prompt.build(overlay));
        prompt.watched = Mutex::new(prompt.watch());
        prompt
    }

    fn build(&self, overlay: &'static str) -> Built {
        let tools: Vec<&str> = self.tools.iter().map(String::as_str).collect();
        let base = rune_context::prompt::base_prompt_with(
            &self.workspace,
            &self.config_root,
            &self.limits,
            &PromptOptions {
                variant: self.experiments.prompt,
                tools: &tools,
                overlay: Some(overlay),
                overlay_switch: self.experiments.overlay,
                without_instruction_files: !self.reads_files,
                refusals: self.refusals.as_deref(),
            },
        );
        Built {
            sizes: crate::ask::instruction_sizes(&base),
            instructions: base.instructions,
            stable_len: base.stable_len,
            overlay,
        }
    }

    fn watch(&self) -> Watched {
        Watched::of(&self.workspace, &self.config_root, self.reads_files)
    }

    /// The instructions with the repository map.
    pub fn instructions(&self) -> String {
        self.mapped.get(
            &lock(&self.built).instructions,
            &self.workspace,
            &crate::ask::map_limits(&self.limits, self.experiments),
        )
    }

    pub fn stable_len(&self) -> usize {
        lock(&self.built).stable_len
    }

    pub fn sizes(&self) -> InstructionSizes {
        let mapped = self.instructions();
        let built = lock(&self.built);
        InstructionSizes {
            // The map follows the base after a blank line.
            map: mapped
                .len()
                .saturating_sub(built.instructions.len().saturating_add(2)),
            ..built.sizes
        }
    }

    /// A line for each instruction file that changed since it was last told.
    pub fn file_changes(&self) -> Vec<String> {
        lock(&self.watched)
            .file_changes(&self.workspace)
            .into_iter()
            .map(|(_, line)| line)
            .collect()
    }

    /// What the results of a step end with: the instruction files that
    /// `changed`, and those of the folders its calls worked in.
    pub fn appendix(
        &self,
        history: &History,
        results: &[CallResult],
        changed: &[String],
    ) -> Option<Appendix> {
        let mut appendix = self
            .reads_files
            .then(|| {
                crate::context_watch::scoped_rules(history, results, &self.workspace, &self.limits)
            })
            .flatten()
            .unwrap_or_default();
        if !changed.is_empty() {
            let update = turn::context_update(changed);
            appendix.text = if appendix.text.is_empty() {
                update
            } else {
                format!("{update}\n{}", appendix.text)
            };
        }
        (!appendix.text.is_empty()).then_some(appendix)
    }

    /// What changed on disk since it was last told, one line each, for the next
    /// prompt to carry.
    pub fn news(&self) -> Vec<String> {
        let mut lines = self.file_changes();
        let mut watched = lock(&self.watched);
        lines.extend(watched.skill_changes(&self.workspace, &self.config_root));
        lines.extend(watched.test_command_change(&self.workspace));
        lines
    }

    /// What the conversation opens with, for a later run that goes on with it.
    pub fn saved(&self, provider: &str, model: &str, tools: Vec<ToolSpec>) -> SavedPrefix {
        let mapped = self.instructions();
        let built = lock(&self.built);
        let watched = lock(&self.watched);
        SavedPrefix::new(
            provider,
            model,
            built.instructions.clone(),
            built.stable_len,
            mapped
                .get(built.instructions.len()..)
                .unwrap_or_default()
                .to_owned(),
            tools,
            watched.file_records(),
            watched.skill_names(),
            watched.test_command(),
        )
    }

    /// Opens with the bytes an earlier run of the conversation sent, and returns
    /// the tools it offered. What changed on disk since then is news.
    pub fn go_on_with(&mut self, saved: SavedPrefix) -> Vec<ToolSpec> {
        self.mapped = MappedInstructions::built(format!("{}{}", saved.instructions, saved.map));
        self.watched = Mutex::new(Watched::seeded(
            &saved.instruction_files,
            saved.skills,
            saved.test_command,
        ));
        let mut built = lock(&self.built);
        built.instructions = saved.instructions;
        built.stable_len = saved.stable_len;
        saved.tools
    }

    /// Writes the notes of another model family into the instructions. The same
    /// family keeps them as they are.
    pub fn write_for(&self, overlay: &'static str) {
        let before = std::mem::replace(&mut lock(&self.built).overlay, overlay);
        let sent =
            |overlay| rune_context::prompt::overlay_active(overlay, self.experiments.overlay);
        if before != overlay && (sent(before) || sent(overlay)) {
            self.rebuild();
        }
    }

    /// Reads everything again. The conversation's prefix has changed, so the
    /// cache is already lost: this is where that costs nothing extra, and the
    /// lines that said a file changed went with the old turns.
    pub fn rebuild(&self) {
        self.mapped.refresh();
        let overlay = lock(&self.built).overlay;
        *lock(&self.built) = self.build(overlay);
        *lock(&self.watched) = self.watch();
    }
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

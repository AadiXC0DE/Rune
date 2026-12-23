//! What a conversation's requests open with, kept as it is until the
//! conversation is compacted, with what changed on disk meanwhile told apart.
//!
//! [`Opening`] is the text and what it was written from. A session holds one
//! among its own state; `rune ask` and editors hold a [`LivePrompt`], which
//! also knows where it reads.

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

/// Where an opening is read from.
#[derive(Clone, Copy)]
pub struct Place<'a> {
    pub workspace: &'a Utf8Path,
    pub limits: &'a BudgetSet,
    pub experiments: Experiments,
    /// The `context` setting: whether instruction files are read.
    pub reads_files: bool,
}

/// What else the instructions depend on when they are written.
pub struct Writes<'a> {
    pub config_root: &'a Utf8Path,
    /// What the user's rules refuse, stated in the instructions.
    pub refusals: Option<&'a str>,
    /// The tools the instructions speak of.
    pub tools: &'a [&'a str],
    /// The model family notes they hold.
    pub overlay: &'static str,
}

/// The instructions as built from disk.
#[derive(Default)]
struct Built {
    instructions: String,
    /// Leading bytes of the instructions that are the same in every workspace.
    stable_len: usize,
    /// Bytes of each section of `instructions`, without the map.
    sizes: InstructionSizes,
}

/// The instructions of a conversation, and what they were built from.
#[derive(Default)]
pub struct Opening {
    built: Mutex<Built>,
    /// The instructions with the repository map, fixed until compaction.
    mapped: MappedInstructions,
    /// The instruction files the prompt was built from, to notice edits.
    watched: Mutex<Watched>,
}

impl Opening {
    /// Builds the opening from the files on disk now.
    pub fn new(place: Place<'_>, writes: &Writes<'_>) -> Self {
        let opening = Self::default();
        opening.write(place, writes);
        opening
    }

    /// Reads everything again. The conversation's prefix has changed, so the
    /// cache is already lost: this is where that costs nothing extra, and the
    /// lines that said a file changed went with the old turns.
    pub fn write(&self, place: Place<'_>, writes: &Writes<'_>) {
        self.map_again();
        let base = rune_context::prompt::base_prompt_with(
            place.workspace,
            writes.config_root,
            place.limits,
            &PromptOptions {
                variant: place.experiments.prompt,
                tools: writes.tools,
                overlay: Some(writes.overlay),
                overlay_switch: place.experiments.overlay,
                without_instruction_files: !place.reads_files,
                refusals: writes.refusals,
            },
        );
        *lock(&self.built) = Built {
            sizes: crate::ask::instruction_sizes(&base),
            instructions: base.instructions,
            stable_len: base.stable_len,
        };
        *lock(&self.watched) = Watched::of(place.workspace, writes.config_root, place.reads_files);
    }

    /// Draws the repository map again at the next request.
    pub fn map_again(&self) {
        self.mapped.refresh();
    }

    /// The instructions with the repository map.
    pub fn instructions(&self, place: Place<'_>) -> String {
        self.mapped.get(
            &lock(&self.built).instructions,
            place.workspace,
            &crate::ask::map_limits(place.limits, place.experiments),
        )
    }

    pub fn stable_len(&self) -> usize {
        lock(&self.built).stable_len
    }

    pub fn sizes(&self, place: Place<'_>) -> InstructionSizes {
        let mapped = self.instructions(place);
        let built = lock(&self.built);
        InstructionSizes {
            // The map follows the base after a blank line.
            map: mapped
                .len()
                .saturating_sub(built.instructions.len().saturating_add(2)),
            ..built.sizes
        }
    }

    /// What the instructions were built from, to notice when it changes.
    pub fn watched(&self) -> MutexGuard<'_, Watched> {
        lock(&self.watched)
    }

    /// What the conversation opens with, for a later run that goes on with it.
    pub fn saved(
        &self,
        place: Place<'_>,
        provider: &str,
        model: &str,
        tools: Vec<ToolSpec>,
    ) -> SavedPrefix {
        let mapped = self.instructions(place);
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
    pub fn go_on_with(&self, saved: SavedPrefix) -> Vec<ToolSpec> {
        self.mapped
            .go_back(format!("{}{}", saved.instructions, saved.map));
        *lock(&self.watched) =
            Watched::seeded(&saved.instruction_files, saved.skills, saved.test_command);
        let mut built = lock(&self.built);
        built.instructions = saved.instructions;
        built.stable_len = saved.stable_len;
        saved.tools
    }

    /// An opening of this text, for a test that reads nothing from disk.
    #[cfg(test)]
    pub fn stated(instructions: &str, stable_len: usize, sizes: InstructionSizes) -> Self {
        Self {
            built: Mutex::new(Built {
                instructions: instructions.to_owned(),
                stable_len,
                sizes,
            }),
            ..Self::default()
        }
    }
}

/// What the results of a step end with: the `changed` lines, and the
/// instruction files of the folders its calls worked in.
pub fn appendix(
    place: Place<'_>,
    history: &History,
    results: &[CallResult],
    changed: &[String],
) -> Option<Appendix> {
    let mut appendix = place
        .reads_files
        .then(|| {
            crate::context_watch::scoped_rules(history, results, place.workspace, place.limits)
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
    /// The model family notes the instructions hold.
    overlay: Mutex<&'static str>,
    opening: Opening,
}

impl LivePrompt {
    /// Builds the opening from the files on disk now.
    pub fn new(
        settings: &Settings,
        paths: &Paths,
        workspace: &Utf8Path,
        tools: Vec<String>,
        overlay: &'static str,
    ) -> Self {
        let prompt = Self {
            workspace: workspace.to_owned(),
            config_root: paths.config_root.clone(),
            limits: settings.limits.clone(),
            experiments: settings.experiments,
            reads_files: settings.context,
            refusals: crate::permissions::refusals(settings),
            tools,
            overlay: Mutex::new(overlay),
            opening: Opening::default(),
        };
        prompt.rebuild();
        prompt
    }

    fn place(&self) -> Place<'_> {
        Place {
            workspace: &self.workspace,
            limits: &self.limits,
            experiments: self.experiments,
            reads_files: self.reads_files,
        }
    }

    /// The instructions with the repository map.
    pub fn instructions(&self) -> String {
        self.opening.instructions(self.place())
    }

    pub fn stable_len(&self) -> usize {
        self.opening.stable_len()
    }

    pub fn sizes(&self) -> InstructionSizes {
        self.opening.sizes(self.place())
    }

    /// A line for each instruction file that changed since it was last told.
    pub fn file_changes(&self) -> Vec<String> {
        self.opening
            .watched()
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
        appendix(self.place(), history, results, changed)
    }

    /// What changed on disk since it was last told, one line each, for the next
    /// prompt to carry.
    pub fn news(&self) -> Vec<String> {
        let mut lines = self.file_changes();
        let mut watched = self.opening.watched();
        lines.extend(watched.skill_changes(&self.workspace, &self.config_root));
        lines.extend(watched.test_command_change(&self.workspace));
        lines
    }

    /// What the conversation opens with, for a later run that goes on with it.
    pub fn saved(&self, provider: &str, model: &str, tools: Vec<ToolSpec>) -> SavedPrefix {
        self.opening.saved(self.place(), provider, model, tools)
    }

    /// Opens with the bytes an earlier run of the conversation sent, and returns
    /// the tools it offered. What changed on disk since then is news.
    pub fn go_on_with(&self, saved: SavedPrefix) -> Vec<ToolSpec> {
        self.opening.go_on_with(saved)
    }

    /// Writes the notes of another model family into the instructions. The same
    /// family keeps them as they are.
    pub fn write_for(&self, overlay: &'static str) {
        let before = std::mem::replace(&mut *lock(&self.overlay), overlay);
        let sent =
            |overlay| rune_context::prompt::overlay_active(overlay, self.experiments.overlay);
        if before != overlay && (sent(before) || sent(overlay)) {
            self.rebuild();
        }
    }

    /// Reads everything again.
    pub fn rebuild(&self) {
        let tools: Vec<&str> = self.tools.iter().map(String::as_str).collect();
        self.opening.write(
            self.place(),
            &Writes {
                config_root: &self.config_root,
                refusals: self.refusals.as_deref(),
                tools: &tools,
                overlay: *lock(&self.overlay),
            },
        );
    }
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

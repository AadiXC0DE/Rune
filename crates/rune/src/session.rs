//! The interactive session.
//!
//! Connects the terminal shell loop to the agent. One turn runs at a time; a
//! line typed while a turn is running is queued rather than refused, which is
//! what makes the shell usable while the model is working.

use std::collections::BTreeMap;
use std::io::{BufRead, IsTerminal as _, Write as _};
use std::sync::{Arc, Mutex};

use camino::{Utf8Path, Utf8PathBuf};
use rune_agent::history::History;
use rune_agent::steering::{Cancellation, SteeringQueue};
use rune_agent::turn::{self, Event, Host, PLAN_MODE_NOTE, StopReason};
use rune_context::mcp::Client as McpClient;
use rune_context::prompt;
use rune_core::budget::BudgetSet;
use rune_core::config::{AutoUpgrade, Effort, PermissionMode, Settings};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::id::SessionId;
use rune_core::paths::Paths;
use rune_net::message::ToolSpec;
use rune_net::provider::Provider;
use rune_net::transport::Endpoint;
use rune_policy::rules::RuleSet;
use rune_term::footer::{ProviderRetry, StatusField, UiState};
use rune_term::notify::Channel;
use rune_term::probe::TerminalEnv;
use rune_term::shell::{Action, ExitReason, Input, InputSource, Shell};
use rune_term::theme::{ColorDepth, Slot, Theme, detect_depth};
use rune_term::transcript::{self, Entry};
use rune_tools::ask_user::Answerer;
use rune_tools::contract::{ExecutionContext, ToolOutput};
use rune_tools::registry::Registry;

use crate::auto_review::AutoReview;
use crate::checkpoint::RestoreAsk;
use crate::context_watch;
use crate::parts::{self, Parts, Place};
use crate::session_log::{self, Recorder};
use approval::Approvals;
use background::{choose_task, task_list};
use calls::{Calls, hyperlinks_enabled};
use commands::{
    GOAL_JUDGE_USAGE, Handled, INIT_PROMPT, Step, TurnCommands, handle_command, report,
};
use compaction::{compact_history, preview_compaction};
use completing::{command_candidates, expand_into_draft};
use composer::{Drafts, attach_image_command, await_submission, prompt_marker};
use context_meter::{Meter, context_view};
use costs::{Costs, Totals, set_budget};
use export::{ExportFormat, copy_command, export_command, export_markdown, last_reply};
use hooks::SessionEnd;
use mentions::names_a_file_without_a_mention;
use models::{TurnModel, resolve_context_window, set_effort};
use permissions::{set_network, set_permissions};
use pickers::confirm_choice;
use plan_block::{PLAN_PIN_MIN_HEIGHT, PlanBlock, plan_progress};
use prefix::{Opening, Prefix};
use profile::set_agent;
use prompt_search::{RecordedPrompts, all_prompts, recorded_prompts};
use questions::TerminalQuestions;
use rewind::{
    NOTHING_TO_REWIND, REWIND_HINT_TURNS, RewindAction, RewindChoice, choose_rewind, named_rewind,
    parse_rewind, restore_for_rewind, rewind_list,
};
use saved::{
    CONTINUING_TURN, RESUME_USAGE, adopt_session, interrupted_prompt, open_saved, render_entries,
    resumed_entries, unfinished_stop,
};
use screen::{
    LiveSink, LockedSink, RowKind, Screen, flush_lines, supports_progress, terminal_height,
    terminal_width, write_sequence,
};
use servers::{mcp_command, mcp_login};
use status::{git_branch, set_statusline};
use stream::{ReasoningMode, Stream};
use text::{error_note, output_lines, shorten, styled};
use theme::{THEME_USAGE, choose_theme, resolve_theme, set_theme_named};
use turn_report::{
    Recovery, report_failed_turn, report_turn, retain_partial_answer, summary_segments,
    summary_separator,
};
use turns::{
    Lanes, TRANSCRIPT_HINT_CALLS, close_turn, run_accessible, run_steerable, run_turn_accessible,
    run_turn_steerable,
};
use typed::append_memory_note;
use undo::{Undo, diff_entries, load_preimages, report_undo, start_checkpoints};
use viewer::view_text;
use warming::{Warming, ends_warming};

mod approval;
mod aside;
mod background;
mod calls;
mod commands;
mod compaction;
mod completing;
mod composer;
mod context_meter;
mod costs;
mod export;
mod go_on;
mod hooks;
mod host;
mod hosts;
mod mentions;
mod model_picker;
mod models;
mod permissions;
mod pickers;
mod plan_block;
mod plan_sign_in;
mod prefix;
mod profile;
mod prompt_search;
mod questions;
mod reconnect;
mod rewind;
mod saved;
mod screen;
mod servers;
mod setup;
mod spending;
mod status;
mod stream;
#[cfg(test)]
mod test_support;
mod text;
mod theme;
mod turn_report;
mod turns;
mod typed;
mod undo;
mod viewer;
mod warming;

pub(crate) use export::call_subject;
pub(crate) use rune_tools::contract::base64_encode;
pub(crate) use saved::attach_results;
pub use setup::{can_open_unconnected, prepare_unconnected};
pub use theme::check_theme;

/// Loads the settings a session continues with on the connection it is given.
pub type Reload = Box<dyn Fn(&crate::provider_setup::Selection) -> Result<Settings>>;

/// Lines to show between two turns.
type Notices = Arc<Mutex<Vec<String>>>;

/// Everything a session needs to run.
pub struct SessionConfig {
    /// What every host is given.
    parts: Parts,
    /// Use canonical line input and append-only labelled output.
    pub accessible: bool,
    /// State paths, used for the session log.
    pub paths: Paths,
    /// Session to resume, when the launch asked to resume one.
    pub resume: Option<SessionId>,
    /// The prompt given on the command line, sent before anything is typed.
    pub first_prompt: Option<String>,
    /// Primary workspace.
    pub workspace: Utf8PathBuf,
    /// Question bridge, enabled only while terminal input is being polled.
    questions: Arc<TerminalQuestions>,
    /// What went wrong meanwhile and was not said yet.
    late: Notices,
    /// Whether the endpoint is a provider's. A session without one opens all the
    /// same, sends nothing, and offers to connect one.
    connected: bool,
    /// Why there is no connection, when there was meant to be one.
    problem: Option<String>,
    /// How to load the settings for another connection; without it they are
    /// read from the files and the environment.
    pub reload: Option<Reload>,
}

/// Host state for a turn.
struct SessionHost {
    /// Whether the active objective is checked before a turn finishes.
    goal_judge: std::sync::atomic::AtomicBool,
    prefix: Prefix,
    usage_paths: Option<Paths>,
    /// Every configured hook, in the order they run.
    hooks: Vec<rune_core::config::Hook>,
    accessible: bool,
    ascii: bool,
    recorder: Option<Arc<Mutex<Recorder>>>,
    /// Where requests go; `/connect` replaces the credential while the
    /// session runs.
    endpoint: Mutex<Endpoint>,
    /// How requests to the endpoint are shaped, per model.
    compat: crate::provider_setup::CompatSource,
    dialect: Box<dyn Provider>,
    /// Model the session sends to, changeable while the session runs.
    ///
    /// Behind a lock because a slash command changes it from the input loop
    /// while a turn reads it on the turn's own thread. It is read once per
    /// request attempt, so the lock is not on the streaming path.
    model: Mutex<String>,
    /// Commands the user ran with `!` since the last prompt, oldest first.
    user_shell: Mutex<Vec<String>>,
    tools: Vec<ToolSpec>,
    rules: Mutex<RuleSet>,
    mode: Mutex<PermissionMode>,
    /// The settings the rules were built from, so `/permissions` can rebuild
    /// them for another mode.
    permission_settings: Settings,
    /// The user file's rules as this session has them: the ones loaded, plus
    /// rules saved from a prompt, less rules deleted with `/permissions`.
    user_rules: Mutex<Vec<rune_core::config::ConfiguredRule>>,
    /// Behind a lock because `/effort` changes it between turns.
    effort: Mutex<Effort>,
    /// Whether the user chose the effort, in the settings or with `/effort`;
    /// otherwise the model's default applies.
    effort_set: std::sync::atomic::AtomicBool,
    /// The model and requested level pairs whose clamping was already told.
    effort_noticed: Mutex<std::collections::BTreeSet<(String, &'static str)>>,
    fast_mode: bool,
    limits: BudgetSet,
    context: ExecutionContext,
    /// The context every tool of the current turn forks, so one interrupt
    /// reaches all of them; replaced with a fresh flag when a turn starts.
    turn_context: Mutex<ExecutionContext>,
    registry: Registry,
    /// MCP connections live until the session host is dropped.
    mcp: Option<Arc<McpClient>>,
    /// Every MCP server of the session, for `/mcp`.
    mcp_panel: Mutex<crate::mcp::Panel>,
    subagent: Option<Arc<crate::subagent::Bridge>>,
    cancellation: Cancellation,
    steering: SteeringQueue,
    lanes: Lanes,
    /// The model ids of the newest catalog the session saw, for `/model`'s
    /// value menu.
    model_ids: Mutex<Vec<String>>,
    /// The models this session has used, newest first, which the model key
    /// steps through when the `model_cycle` setting names none.
    recent_models: Mutex<Vec<String>>,
    /// The message of the last failed or interrupted turn and how it can be
    /// recovered, for `/retry` and Enter on an empty draft.
    last_failed: Mutex<Option<(String, Recovery)>>,
    /// Where the resumed session's last turn stopped, while Enter on an empty
    /// draft can still continue it.
    continue_offer: Mutex<Option<crate::continue_turn::StopPoint>>,
    /// What the running turn's refusal was for, as the provider named it.
    refusal: Mutex<Option<String>>,
    plan_block: PlanBlock,
    /// Workspace paths offered by `@` mentions and Tab completion.
    files: crate::file_index::SharedIndex,
    /// Workspace-relative paths this session read, changed or mentioned.
    touched: Mutex<std::collections::BTreeSet<String>>,
    drafts: Drafts,
    events: Arc<Mutex<Vec<Event>>>,
    /// The pending or active retry, drawn only through the live footer.
    provider_retry: Mutex<Option<ProviderRetry>>,
    meter: Meter,
    /// Largest answer the current model produces, or zero when unknown.
    output_limit: std::sync::atomic::AtomicU64,
    /// What the provider's models cost.
    prices: crate::spend::PriceBook,
    /// Whether the fetched catalog says the current model takes images.
    vision: std::sync::atomic::AtomicBool,
    /// Images tools returned, carried into every request.
    tool_images: crate::attachments::ToolImages,
    costs: Costs,
    /// Whether sandboxed shell commands may use the network; `/network` sets it.
    network: std::sync::atomic::AtomicBool,
    approvals: Approvals,
    /// Theme the status line is drawn with.
    theme: Mutex<Theme>,
    /// The theme name in force, as the user wrote it.
    theme_name: Mutex<String>,
    /// Session identifier, shown shortened in the status line.
    ///
    /// Behind a lock because `/new` replaces it while the session runs, and the
    /// status line reads it through `&self`.
    session_id: Mutex<String>,
    /// Workspace, shown as given.
    workspace: String,
    /// What the terminal reported at startup.
    caps: rune_term::probe::TerminalCaps,
    calls: Calls,
    screen: Screen,
    /// How many colors the terminal renders.
    depth: ColorDepth,
    /// Complete recorded conversation, retained even when model context compacts.
    transcript: Mutex<Vec<Entry>>,
    /// The conversation's stored tool results as of the last finished turn,
    /// which the transcript viewer reads full outputs from.
    results: Mutex<Option<rune_tools::result_store::Store>>,
    /// History turns already captured, adjusted whenever compaction renumbers it.
    transcript_history_len: std::sync::atomic::AtomicUsize,
    /// Viewer rows of collapsed entries, kept between openings.
    viewer_cache: transcript::SharedBodies,
    /// The one-time hints used and shown.
    hints: Mutex<crate::hints::Hints>,
    /// Images attached in this session, put into every request.
    images: crate::attachments::SessionImages,
    /// The id the next attached image gets.
    next_image: std::sync::atomic::AtomicU64,
    /// Whether the model accepts images, when its catalog entry said.
    model_vision: Mutex<Option<bool>>,
    /// Whether this turn has shown a hint already.
    hint_shown: std::sync::atomic::AtomicBool,
    /// The line being typed while a turn runs, with the caret's display column.
    ///
    /// Held on the host because the streaming thread redraws the whole frame
    /// for every token, and a frame drawn without this would put an empty
    /// prompt over the correction the user is halfway through typing. The
    /// column is the reader's rather than one worked out from the text, because
    /// the caret may be mid-line and a wide character takes two columns.
    typed: Mutex<(String, usize)>,
    /// Ordered upstream provider preference.
    provider_order: Vec<String>,
    /// Whether requests are restricted to that preference.
    provider_strict: bool,
    stream: Stream,
    /// Whether file targets are written as terminal hyperlinks.
    hyperlinks: bool,
    /// How the user is notified while the terminal is unfocused.
    notify_channel: Channel,
    /// When the turn now running sent its first request.
    turn_started: Mutex<Option<std::time::Instant>>,
    /// Settles actions no rule decides, in `auto` mode.
    review: AutoReview,
    /// Requests made outside the main loop, waiting to be counted.
    helper_usage: crate::helper_usage::HelperUsage,
    undo: Undo,
    /// Failures of hooks run on their own thread, not yet in the transcript.
    hook_notices: Arc<Mutex<Vec<String>>>,
    /// Whether the session is planning: only reads and plan updates may run.
    planning: std::sync::atomic::AtomicBool,
    /// Whether commands run without a sandbox: none works here and the user
    /// allowed that. Decided once, at the start.
    unsandboxed: bool,
    /// Branch of the workspace's repository, read at the start and after
    /// each turn.
    branch: Mutex<Option<String>>,
    /// Status row fields shown, highest priority first; `/statusline` changes it.
    statusline: Mutex<Vec<StatusField>>,
    questions: Arc<TerminalQuestions>,
    /// The questions asked with `/btw`.
    asides: Arc<aside::Asides>,
    warming: Warming,
    /// Model a custom command chose for the next prompt only.
    pending_model: Mutex<Option<String>>,
    /// The model that held the conversation until another was chosen, until the
    /// next request: it shortens a conversation the new one cannot hold.
    earlier: Mutex<Option<rune_agent::earlier::Earlier>>,
    /// Custom commands whose ignored directives were already reported.
    ignored_reported: Mutex<std::collections::BTreeSet<String>>,
    /// The agent profile in force; its allow list filters the advertised tools.
    agent: Mutex<Option<rune_core::agent_profile::AgentProfile>>,
    /// Whether there is a connection, and the card that sets one up.
    setup: setup::Setup,
}

impl SessionHost {
    /// Puts a finished call's row in scrollback, with what it changed under it.
    fn commit_finished(
        &self,
        call: &turn::PreparedCall,
        output: &ToolOutput,
        elapsed: std::time::Duration,
    ) {
        let row = self.finished_row(call, output, elapsed);
        if self.accessible {
            // Words for glyphs, and the plain separators with them.
            let mut lines = transcript::accessible_lines(&[Entry::tool(row.plain(true))]);
            if !output.is_error {
                lines.extend(Self::accessible_changes(call, output));
            }
            self.commit_lines(&lines);
        } else {
            let mut lines = self.styled_tool_rows(&row, output.is_error);
            if !output.is_error {
                lines.extend(self.change_preview(call, output));
            }
            self.commit_as(RowKind::Tool, &lines);
        }
    }
}

/// Runs an interactive session.
///
/// Returns the exit code the process should use.
pub fn run<R: BufRead + Send + 'static, W: std::io::Write + Send + 'static>(
    mut config: SessionConfig,
    input: R,
    output: W,
) -> Result<u8> {
    // Every width measured from here on, the first frame included, has to agree
    // with how the terminal draws ambiguous characters.
    rune_term::width::set_ambiguous_width(config.parts.settings.ambiguous_width);
    // A console that does not take terminal sequences would print them as
    // text, so it gets the line interface.
    #[cfg(windows)]
    let console_notice: Option<&str> = if !config.accessible
        && std::io::IsTerminal::is_terminal(&std::io::stdout())
        && !rune_term::modes::enable_virtual_terminal()
    {
        config.accessible = true;
        Some(CONSOLE_WITHOUT_SEQUENCES)
    } else {
        None
    };
    #[cfg(not(windows))]
    let console_notice: Option<&str> = None;
    let Parts {
        settings,
        endpoint,
        compat,
        prices,
        helper_usage,
        rules,
        registry,
        tools,
        subagent,
        servers,
        direct,
        review,
        context,
        notices,
    } = config.parts;
    let limits = settings.limits.clone();
    let model_limits =
        crate::model_limits::resolve(&settings, &config.paths, &settings.model, None);
    let checkpoint_notices = config.late;
    let refusals = crate::permissions::refusals(&settings);
    let prompt = prompt::base_prompt_with(
        &config.workspace,
        &config.paths.config_root,
        &limits,
        &prompt::PromptOptions {
            variant: settings.experiments.prompt,
            tools: &tool_names(&tools),
            overlay: Some(compat.resolve(&settings.model).1.prompt_overlay),
            overlay_switch: settings.experiments.overlay,
            without_instruction_files: !settings.context,
            refusals: refusals.as_deref(),
        },
    );
    let instruction_sizes = crate::ask::instruction_sizes(&prompt);

    // A resumed session continues its stored conversation; a new one starts
    // empty and writes a fresh log.
    let (recorder, mut history) = if let Some(id) = &config.resume {
        session_log::load(&config.paths, id)?
    } else {
        let id = SessionId::generate();
        let recorder = Recorder::create(&config.paths, &id)?;
        // Recorded before the first turn, so the session is attributable to its
        // workspace even if the run ends immediately.
        recorder.set_workspace(&config.workspace)?;
        (recorder, History::new())
    };
    // Pins added from here on reach the model as updates, not in the prefix.
    history.freeze_pins();
    let results_notice = attach_results(&mut history, &config.paths, &recorder.id());
    let takeover_notice = recorder.takeover_notice();

    // Opened once. A history that failed to load is not fatal: recall is a
    // convenience, and losing it must not cost the session.
    let history_file = crate::prompt_history::History::open(&config.paths).ok();

    // Discovered once, because a command file that changes mid-session would
    // otherwise make an invocation mean two different things.
    let commands =
        rune_context::commands::discover(&config.workspace, &Paths::from_process().config_root)
            .unwrap_or_default();

    // Read before raw mode, so a bad file stops the start on a plain terminal.
    let keymap = crate::keys_file::load(&config.paths.keys_file())?;

    // Enable raw input before announcing the session. Otherwise input sent in
    // response to the banner can have its Enter translated by canonical mode
    // before the key reader starts, leaving a complete prompt unsubmitted.
    let mut reader = if config.accessible {
        rune_term::input::KeyReader::line_mode()
    } else {
        rune_term::input::KeyReader::new()
    };
    if let Some(keymap) = keymap {
        reader.set_keymap(keymap);
    }
    let keyed = reader.is_active();
    rune_term::modes::before_exit(rune_exec::session::end_all);

    let probe = rune_term::probe::run(
        TerminalEnv::from_lookup(|k| std::env::var(k).ok()),
        keyed && !config.accessible && std::env::var("RUNE_NO_PROBE").as_deref() != Ok("1"),
    );
    reader.type_ahead(&probe.typed);
    rune_term::modes::push_keyboard(probe.caps.key_protocol());
    if probe.ran {
        rune_term::modes::enable_focus();
    }

    // Resolved before the host literal because the registry is moved into it,
    // and because the reasoning lane's colour has to be read off the theme
    // before the theme itself moves into the host.
    let (theme, theme_warning) = resolve_theme(
        &settings,
        &config.paths,
        rune_term::theme::terminal_is_light(&probe.caps),
    );
    let depth = detect_depth(&settings.color, std::io::stdout().is_terminal(), |key| {
        std::env::var(key).ok()
    });
    let reasoning_escape = theme.sgr(Slot::Dim, depth);

    let session_images = crate::attachments::SessionImages::default();

    let (initial_context, context_source) = recorder.resumed_context();
    let (transcript, initial_totals, interrupted, unfinished) = if let Some(id) = &config.resume {
        let state = session_log::inspect(&config.paths, id)?;
        (
            resumed_entries(&history, &state),
            Totals::from_saved(&state),
            interrupted_prompt(&state),
            unfinished_stop(&state, &history),
        )
    } else {
        (Vec::new(), Totals::default(), None, None)
    };
    let session_id = recorder.id();
    let recorder = Arc::new(Mutex::new(recorder));
    let (checkpoints, no_repository) = start_checkpoints(
        &config.paths,
        &config.workspace,
        settings.checkpoints,
        session_id.as_str(),
        &recorder,
        &checkpoint_notices,
    );
    if let Some(checkpoints) = &checkpoints {
        checkpoints.prepare();
    }
    // Without a repository the edit pre-images are kept on disk instead, so
    // `/undo` still works after a restart.
    // A resumed session can undo the turns it ran before, so its timeline is
    // rebuilt from the checkpoints and restores its log holds.
    if let (Some(checkpoints), Some(id)) = (&checkpoints, &config.resume) {
        checkpoints.follow_log(&config.paths, id, false);
    }
    let (preimage_dir, preimage_count, resumed_undo) = if no_repository {
        let dir = config.paths.session_dir(&session_id).join("preimages");
        let loaded = load_preimages(&dir);
        if let Ok(mut notices) = checkpoint_notices.lock() {
            notices.extend(loaded.notices);
        }
        (Some(dir), loaded.count, loaded.undo)
    } else {
        (None, 0, BTreeMap::new())
    };
    let live_tail = Arc::new(Mutex::new(Vec::new()));
    let context = context.with_live_tail(Arc::clone(&live_tail));
    // A resumed session with the same provider and model opens with the
    // instructions and tools it was started with, so the provider's cached
    // prefix still applies; changes on disk since reach it as updates.
    let saved_prefix = config.resume.as_ref().and_then(|id| {
        crate::session_prefix::load(&config.paths, id).filter(|saved| {
            saved.fits(settings.provider.as_str(), &settings.model, |name| {
                tools.iter().any(|tool| tool.name == name) || registry.get(name).is_some()
            })
        })
    });
    let reuse_prefix = saved_prefix.is_some();
    let (opening, tools) = match saved_prefix {
        Some(saved) => (
            Opening {
                mapped: prompt::MappedInstructions::built(format!(
                    "{}{}",
                    saved.instructions, saved.map
                )),
                watched: context_watch::Watched::seeded(
                    &saved.instruction_files,
                    saved.skills,
                    saved.test_command,
                ),
                instructions: saved.instructions,
                stable_len: saved.stable_len,
            },
            saved.tools,
        ),
        None => (
            Opening {
                instructions: prompt.instructions,
                stable_len: prompt.stable_len,
                mapped: prompt::MappedInstructions::default(),
                watched: context_watch::Watched::of(
                    &config.workspace,
                    &config.paths.config_root,
                    settings.context,
                ),
            },
            tools,
        ),
    };
    let hyperlinks = hyperlinks_enabled(
        &settings.hyperlinks,
        &probe.caps,
        depth,
        config.accessible,
        |key| std::env::var(key).ok(),
    );
    let notify_channel = if keyed && !config.accessible && std::io::stdout().is_terminal() {
        rune_term::notify::channel(
            rune_term::notify::Notify::from_setting(&settings.notify),
            &probe.caps,
        )
    } else {
        Channel::None
    };
    let mut host = SessionHost {
        prefix: Prefix::new(
            opening,
            instruction_sizes,
            settings
                .agent
                .as_ref()
                .and_then(crate::agent_profiles::instructions_block),
        ),
        usage_paths: Some(config.paths.clone()),
        hooks: settings.hooks.clone(),
        accessible: config.accessible,
        ascii: settings.ascii,
        recorder: Some(Arc::clone(&recorder)),
        endpoint: Mutex::new(endpoint),
        compat,
        dialect: Box::new(crate::attachments::SharedImages {
            dialect: crate::provider_setup::dialect_for(&settings.provider),
            data: Arc::clone(&session_images),
        }),
        model: Mutex::new(settings.model.clone()),
        user_shell: Mutex::new(Vec::new()),
        tools,
        rules: Mutex::new(rules),
        mode: Mutex::new(settings.permission_mode),
        permission_settings: settings.clone(),
        user_rules: Mutex::new(settings.user_rules.clone()),
        effort: Mutex::new(settings.effort),
        effort_set: std::sync::atomic::AtomicBool::new(
            settings.source_of("effort") != rune_core::config::Layer::Default,
        ),
        effort_noticed: Mutex::new(std::collections::BTreeSet::new()),
        fast_mode: settings.fast_mode,
        limits: limits.clone(),
        turn_context: Mutex::new(context.fork()),
        context,
        registry,
        mcp: direct,
        mcp_panel: Mutex::new(servers),
        subagent,
        cancellation: config.questions.cancellation.clone(),
        steering: SteeringQueue::from_limits(&limits),
        lanes: Lanes::default(),
        model_ids: Mutex::new(Vec::new()),
        recent_models: Mutex::new(vec![settings.model.clone()]),
        last_failed: Mutex::new(interrupted.map(|text| (text, Recovery::None))),
        continue_offer: Mutex::new(unfinished),
        refusal: Mutex::new(None),
        plan_block: PlanBlock::new(terminal_height() >= PLAN_PIN_MIN_HEIGHT),
        files: crate::file_index::SharedIndex::default(),
        touched: Mutex::new(std::collections::BTreeSet::new()),
        drafts: Drafts::default(),
        events: Arc::new(Mutex::new(Vec::new())),
        goal_judge: std::sync::atomic::AtomicBool::new(false),
        provider_retry: Mutex::new(None),
        meter: Meter::new(
            initial_context,
            context_source,
            model_limits.context_window.unwrap_or_default(),
        ),
        prices,
        vision: std::sync::atomic::AtomicBool::new(false),
        tool_images: crate::attachments::ToolImages::default(),
        network: std::sync::atomic::AtomicBool::new(settings.shell_network),
        approvals: Approvals::default(),
        costs: Costs::new(
            settings
                .limits
                .get(rune_core::budget::LimitName::SessionSpendCents)
                .value()
                .map(|cents| cents.saturating_mul(10_000)),
            initial_totals,
        ),
        output_limit: std::sync::atomic::AtomicU64::new(
            model_limits.max_output.unwrap_or_default(),
        ),
        theme: Mutex::new(theme),
        theme_name: Mutex::new(settings.theme.clone().unwrap_or_else(|| "auto".to_owned())),
        session_id: Mutex::new(
            recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .id()
                .to_string(),
        ),
        workspace: config.workspace.to_string(),
        calls: Calls::new(
            settings.collapse_tool_calls,
            live_tail,
            settings.motion == "reduced",
        ),
        // Seeded from the terminal and refreshed on every frame, so a window
        // resized while the session runs is picked up.
        screen: Screen::new(
            (terminal_width(), terminal_height()),
            keyed && !config.accessible && supports_progress(|key| std::env::var(key).ok()),
            keyed
                && !config.accessible
                && settings.terminal_title
                && probe.caps.env.term.as_deref() != Some("dumb"),
        ),
        caps: probe.caps,
        depth,
        transcript: Mutex::new(transcript),
        results: Mutex::new(Some(history.result_store().clone())),
        transcript_history_len: std::sync::atomic::AtomicUsize::new(history.len()),
        viewer_cache: transcript::SharedBodies::default(),
        hints: Mutex::new(crate::hints::Hints::load(&config.paths.state_root)),
        hint_shown: std::sync::atomic::AtomicBool::new(false),
        images: Arc::clone(&session_images),
        next_image: std::sync::atomic::AtomicU64::new(1),
        model_vision: Mutex::new(None),
        typed: Mutex::new((String::new(), 0)),
        provider_order: settings.provider_order.clone(),
        provider_strict: settings.provider_strict,
        stream: Stream::new(
            reasoning_escape,
            ReasoningMode::from_setting(&settings.reasoning),
        ),
        hyperlinks,
        notify_channel,
        turn_started: Mutex::new(None),
        review,
        helper_usage,
        undo: Undo::new(
            checkpoints,
            checkpoint_notices,
            preimage_dir,
            resumed_undo,
            preimage_count,
        ),
        hook_notices: Arc::default(),
        warming: Warming::new(crate::cache_warming::WARM_INTERVAL),
        asides: Arc::default(),
        pending_model: Mutex::new(None),
        earlier: Mutex::new(None),
        ignored_reported: Mutex::new(std::collections::BTreeSet::new()),
        agent: Mutex::new(settings.agent.clone()),
        setup: setup::Setup::new(config.connected),
        planning: std::sync::atomic::AtomicBool::new(false),
        unsandboxed: settings.allow_unsandboxed && !rune_exec::detect().support().is_full(),
        branch: Mutex::new(git_branch(&config.workspace)),
        statusline: Mutex::new(
            settings
                .statusline
                .iter()
                .filter_map(|name| StatusField::from_name(name))
                .collect(),
        ),
        questions: config.questions,
    };
    if !reuse_prefix {
        host.save_prefix();
    }
    if let Some(board) = host.agent_board() {
        board.set_announce(host.accessible);
    }
    if let Ok(mut inline) = host.screen.inline.lock() {
        inline.set_synchronized(host.caps.env.term.as_deref() != Some("dumb"));
    }
    if context_source.is_none() {
        host.estimate_context(&history)?;
    }

    // The stream is shared: the loop writes to it, and the host writes to it
    // while a turn is running so streamed text appears as it arrives. Sharing
    // one lock rather than nesting two is what keeps those writes ordered.
    let out: LiveSink = Arc::new(Mutex::new(output));
    if let Ok(mut slot) = host.screen.live_out.lock() {
        *slot = Some(Arc::clone(&out));
    }

    // The context window is resolved before anything is drawn. The session used
    // to announce itself first and correct the figure a moment later, which
    // meant the status line showed the compiled default for as long as the
    // lookup took and then changed under the reader. A wrong number that
    // corrects itself is worse than a number that arrives late: it is
    // indistinguishable from a right one while it is on screen.
    if config.connected && !settings.offline {
        resolve_context_window(&host, &settings, &config.paths);
    }

    // A draft a session in this workspace could not send comes back.
    let restored_notice = if keyed && !config.accessible {
        let (place, left) = crate::draft::open(&config.paths, &config.workspace);
        *lock_value(&host.drafts.autosave) = place;
        left.map(|text| {
            if reader.line().is_empty() {
                reader.replace(&text);
            }
            crate::draft::RESTORED
        })
    } else {
        None
    };

    // The session identifier is announced up front so a resumed-or-new session
    // can be named later without consulting the listing. It goes through the
    // renderer like everything else, so the rows it occupies are known to the
    // component that later redraws over them.
    {
        let banner = format!(
            "session {}",
            recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .id()
        );
        let about = settings.banner.then(|| {
            version_row(
                crate::version::VERSION,
                &host.shown_model(),
                host.mode().label(),
                &config.workspace,
                rune_core::paths::home_directory().as_deref(),
                host.ascii,
            )
        });
        let mut opening = if config.accessible {
            let mut entries = vec![Entry::notice(banner)];
            entries.extend(about.map(Entry::notice));
            entries.push(Entry::notice(
                "accessible mode: enter one line per prompt; /cancel stops a running turn; /exit quits",
            ));
            transcript::accessible_lines(&entries)
        } else {
            let dim = host.theme().sgr(Slot::Dim, host.depth);
            let tip = (about.is_some() && keyed).then(|| next_tip(&config.paths.state_root));
            // One row: the line is a summary, cut rather than wrapped.
            let width = usize::from(host.width());
            let about = about.map(|about| shorten(&about, width, host.ascii));
            intro_rows(banner, about, tip, &dim)
        };
        let notices: Vec<Entry> = theme_warning
            .iter()
            .chain(notices.iter())
            .map(Entry::warning)
            .chain(results_notice.iter().map(Entry::notice))
            .chain(takeover_notice.iter().map(Entry::notice))
            .chain(restored_notice.iter().map(|text| Entry::notice(*text)))
            .chain(console_notice.iter().map(|text| Entry::notice(*text)))
            .collect();
        opening.extend(host.entry_rows(&notices));
        // Replay only for an interactive resume. These settled rows enter the
        // terminal's scrollback once, before the composer accepts any input.
        if (keyed || config.accessible) && config.resume.is_some() {
            let entries = host
                .transcript
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            opening.extend(host.entry_rows(&entries));
        }
        // Text typed while the terminal was queried is the first draft.
        let (prompt_row, caret) = if reader.line().is_empty() {
            host.idle_prompt()
        } else {
            transcript::render_draft_at(
                &prompt_marker(&host),
                reader.line(),
                reader.column(),
                usize::from(host.width()),
            )
        };
        if host.screen.title_enabled {
            lock_value(&host.screen.pending_escapes).extend_from_slice(b"\x1b[22;2t");
            rune_term::modes::mark(|modes| modes.title_pushed = true);
            host.set_title_state("idle");
        }
        let painted = host.paint(&opening, None, &prompt_row, &[], caret)?;
        if let Ok(mut sink) = out.lock() {
            sink.write_all(&painted)?;
            sink.flush()?;
        }
        // Lets a terminal test check that a crash leaves the terminal usable.
        #[cfg(debug_assertions)]
        assert!(
            std::env::var("RUNE_DEBUG_PANIC_AFTER_FIRST_FRAME").as_deref() != Ok("1"),
            "debug panic after the first frame"
        );
    }
    // Built after the first frame, so the banner never waits on a walk.
    if keyed && !config.accessible {
        host.files = crate::file_index::SharedIndex::start(host.context.workspace().to_owned());
    }

    host.with_event_hooks(&Cancellation::new(), |hooks| {
        hooks.observe(
            rune_core::config::HookEvent::SessionStart,
            &crate::hooks::payload("resumed", config.resume.is_some()),
        );
    });

    // A resumed session keeps the title it was given.
    let is_first_prompt = settings.session_titles
        && config.resume.is_none()
        && recorder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .title_is_unset();

    // An accessible session reads its lines on a thread of their own, so a
    // running turn can notice `/cancel` without waiting for a whole line.
    let source: Box<dyn InputSource> = if config.accessible {
        Box::new(rune_term::shell::LineChannel::spawn(input))
    } else {
        Box::new(rune_term::shell::StdinSource::new(input))
    };
    // The prompt of the command line is sent first, and is only ever text: a
    // script may have put someone else's words there, so a leading `!` or `/`
    // means nothing.
    let first = config.first_prompt.take();
    host.setup.explain(config.problem.take());
    let mut live = Live {
        reader,
        source,
        out,
        keyed,
        limits,
        recorder,
        history,
        history_file,
        commands,
        is_first_prompt,
        retry_next: first,
        looks_for_upgrades: true,
        config: Standing {
            accessible: config.accessible,
            connected: config.connected,
            settings,
            paths: config.paths,
            workspace: config.workspace,
            reload: config.reload,
        },
        host,
    };
    loop {
        live = match converse(live)? {
            Ended::Left(code) => return Ok(code),
            Ended::Moved(mut live, to) => {
                reconnect::arrive(&mut live, *to)?;
                *live
            }
        };
    }
}

/// A session between two turns, with everything that outlives a change of
/// connection.
struct Live {
    reader: rune_term::input::KeyReader,
    source: Box<dyn InputSource>,
    out: LiveSink,
    /// Whether keys are read one at a time.
    keyed: bool,
    limits: BudgetSet,
    recorder: Arc<Mutex<Recorder>>,
    history: History,
    history_file: Option<crate::prompt_history::History>,
    commands: rune_context::commands::Discovery,
    /// Whether the next prompt names the session.
    is_first_prompt: bool,
    /// A message to send before anything is read.
    retry_next: Option<String>,
    /// Whether a newer release is still to be looked for.
    looks_for_upgrades: bool,
    config: Standing,
    /// Last, so it is dropped before what it draws through.
    host: SessionHost,
}

/// What a session was started with that is still asked about while it runs.
struct Standing {
    accessible: bool,
    /// Whether the session has a provider to send to.
    connected: bool,
    /// The settings of the connection in use.
    settings: Settings,
    paths: Paths,
    workspace: Utf8PathBuf,
    reload: Option<Reload>,
}

/// How a conversation came to stop reading input.
enum Ended {
    /// The session is over, with this exit code.
    Left(u8),
    /// It goes on, on this other connection.
    Moved(Box<Live>, Box<reconnect::Destination>),
}

/// Reads input and runs turns on one connection, until the session ends or
/// moves to another one.
fn converse(live: Live) -> Result<Ended> {
    let Live {
        mut reader,
        mut source,
        out,
        keyed,
        limits,
        recorder,
        mut history,
        mut history_file,
        commands,
        mut is_first_prompt,
        mut retry_next,
        looks_for_upgrades,
        config,
        host,
    } = live;
    let provider_name = config.settings.provider.to_string();
    let endpoint_url = lock_value(&host.endpoint).base_url.clone();
    // Every way out of the session from here runs its `session_end` hooks.
    let mut session_end = SessionEnd {
        host: &host,
        reason: Some("error"),
    };

    // The Escape gesture spans presses, so it outlives a single read.
    let mut cancellation_gesture = rune_term::shell::EscapeGesture::default();

    // A session with no model asks for one now, before the first turn, because
    // a turn cannot be sent without an identifier. A terminal drives the picker,
    // and a caller that cannot answer is refused here rather than at the
    // endpoint, where an empty model comes back as an opaque protocol error.
    let mut pick_first = config.connected && !config.settings.has_model();
    if pick_first && !keyed {
        return Err(rune_core::config::unconfigured_model_error());
    }
    if !config.connected && keyed {
        host.setup.open(None);
    }

    // Held rather than read off the config at the point of use, because the
    // input closure borrows the config and a model chosen mid-session has to be
    // able to build a catalog from the same settings the session started with.
    let settings = config.settings.clone();
    let mut completion_context = ExecutionContext::new(config.workspace.clone());
    for root in &settings.additional_directories {
        completion_context = completion_context.with_root(root.clone());
    }
    let completion_limits = rune_tools::workspace::FileLimits::from_budget(&limits);
    let completions = command_candidates(&commands.commands);

    // The prompts already recorded in this workspace, oldest first, which is
    // the order the up arrow walks backwards through. Refreshed after each
    // turn so a prompt typed now is recallable next, and read from the file
    // rather than kept beside it so there is one source of truth.
    let mut recall = recorded_prompts(history_file.as_ref(), &config.workspace);
    // Every recorded prompt, for a history search across workspaces.
    let mut everywhere = all_prompts(history_file.as_ref());

    // One handler for both input paths, so a keystroke and a piped line mean
    // exactly the same thing.
    //
    // The model commands are reported to the caller rather than acted on here,
    // because choosing one needs the input reader to run a picker and the
    // status line to be redrawn, both of which live outside this closure.
    //
    // The recorded prompts are passed in rather than captured, so the loop that
    // owns them can re-read them between submissions for the up arrow.
    let mut handle_input = |input: Input,
                            sink: &mut LockedSink,
                            history_file: &mut Option<crate::prompt_history::History>,
                            reader: &mut rune_term::input::KeyReader,
                            gesture: &mut rune_term::shell::EscapeGesture,
                            line_input: Option<&mut dyn InputSource>|
     -> Result<Step> {
        // An empty line continues a resumed turn that stopped part way.
        let input = match input {
            Input::Empty if lock_value(&host.continue_offer).is_some() => {
                Input::Prompt(String::new())
            }
            input => input,
        };
        match input {
            Input::Command { name, arguments } => {
                // Built here rather than captured, so the status a command
                // reports is the state at the moment it runs.
                host.absorb_helper_usage();
                let info = host.info(&provider_name, &endpoint_url);
                // Command output is buffered rather than written straight out,
                // because it has to be committed through the renderer: text
                // written directly lands at the caret, inside the region the
                // session repaints, and the screen then shows a mix of the two.
                let mut captured: Vec<u8> = Vec::new();
                let handled = handle_command(
                    &name,
                    &arguments,
                    &commands,
                    history_file.as_ref(),
                    &config.workspace,
                    &info,
                    &mut captured,
                )?;
                if name == "help" {
                    let _ = writeln!(
                        captured,
                        "\n{}",
                        rune_term::input::render_bindings_help(reader.is_active(), reader.keymap())
                    );
                    // A terminal reads it in the viewer instead of scrollback.
                    if reader.is_active() && !host.accessible {
                        let text = String::from_utf8_lossy(&captured).trim_end().to_owned();
                        view_text(
                            reader,
                            &host,
                            vec![Entry::notice("commands and keys"), Entry::notice(&text)],
                        )?;
                        return Ok(Step::Continue);
                    }
                }
                let mut note = |text: String| captured.extend_from_slice(text.as_bytes());
                // A model chosen by a command belongs to the prompt right after
                // it, so any other command in between drops it.
                lock_value(&host.pending_model).take();
                if ends_warming(&handled) {
                    host.stop_warming();
                }
                match handled {
                    Handled::Exit => return Ok(Step::Exit),
                    Handled::PickModel => return Ok(Step::PickModel),
                    Handled::Theme(None) => return Ok(Step::PickTheme),
                    Handled::Tasks => return Ok(Step::Tasks),
                    Handled::Theme(Some(name)) => {
                        note(set_theme_named(&host, &config.paths, &name));
                    }
                    Handled::Copy(_) if host.accessible => {
                        note("accessible mode: copy the reply from terminal scrollback".to_owned());
                    }
                    Handled::Copy(arguments) => {
                        // The reply is read from the conversation rather than
                        // from the screen, because what is on screen has been
                        // wrapped and styled and is no longer the text.
                        let title = recorder
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .title();
                        note(copy_command(
                            &host,
                            &arguments,
                            last_reply(&history),
                            || {
                                let written = lock_value(&recorder).conversation()?;
                                Ok(export_markdown(
                                    title.as_deref(),
                                    &host.session_id_name(),
                                    written.turns(),
                                ))
                            },
                        ));
                    }
                    Handled::Diff(path) => match diff_entries(&host, path.as_deref()) {
                        Ok(entries) if reader.is_active() && !host.accessible => {
                            view_text(reader, &host, entries)?;
                        }
                        Ok(entries) => {
                            for entry in entries {
                                note(format!("{}\n", entry.text));
                            }
                        }
                        Err(line) => note(line),
                    },
                    Handled::Export(arguments) => {
                        let recorder = recorder
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        note(export_command(
                            &arguments,
                            &config.workspace,
                            &host.session_id_name(),
                            |format| match format {
                                ExportFormat::Markdown => Ok(export_markdown(
                                    recorder.title().as_deref(),
                                    &host.session_id_name(),
                                    recorder.conversation()?.turns(),
                                )
                                .into_bytes()),
                                ExportFormat::Html => {
                                    recorder.export_html().map(String::into_bytes)
                                }
                                ExportFormat::Jsonl => {
                                    let mut bytes = Vec::new();
                                    recorder.export_jsonl(&mut bytes)?;
                                    Ok(bytes)
                                }
                            },
                        ));
                    }
                    Handled::Retry => match host.failed_message() {
                        Some(text) => return Ok(Step::Retry(text)),
                        None => note("nothing to retry".to_owned()),
                    },
                    Handled::Connect(provider) => return Ok(Step::Connect(provider)),
                    Handled::Image(path) => note(attach_image_command(
                        &host,
                        reader,
                        &config.workspace,
                        &path,
                    )),
                    Handled::Init => {
                        let exists = config.workspace.join("AGENTS.md").exists();
                        let go = !exists
                            || confirm_choice(
                                reader,
                                &host,
                                &sink.stream,
                                "AGENTS.md exists; ask the model to update it?",
                            )?;
                        if go {
                            *lock_value(&host.drafts.echo_as) = Some("/init".to_owned());
                            return Ok(Step::Retry(INIT_PROMPT.to_owned()));
                        }
                        note("AGENTS.md left as it is".to_owned());
                    }
                    Handled::TerminalSetup if host.accessible => {
                        note("terminal setup needs the interactive terminal".to_owned());
                    }
                    Handled::TerminalSetup => {
                        let setup = crate::terminal_setup::plan(
                            &host.caps,
                            rune_core::paths::home_directory().as_deref(),
                            crate::terminal_setup::Os::current(),
                        );
                        flush_lines(&host, sink, &setup.lines())?;
                        if let crate::terminal_setup::Setup::Write { path, .. } = &setup {
                            let question = format!("write this to {path}?");
                            let reply = if confirm_choice(reader, &host, &sink.stream, &question)? {
                                crate::terminal_setup::apply(&setup)
                                    .unwrap_or_else(|err| err.message().to_owned())
                            } else {
                                format!("left {path} unchanged")
                            };
                            note(reply);
                        }
                    }
                    Handled::NewSession => {
                        // Handled here because the recorder and the conversation
                        // both live in this closure, and starting a fresh
                        // conversation means replacing both together.
                        let id = SessionId::generate();
                        let fresh = Recorder::create(&config.paths, &id)?;
                        fresh.set_workspace(&config.workspace)?;
                        host.settle_checkpoints();
                        host.absorb_helper_usage();
                        lock_value(&host.costs.spending).begin(
                            &host.session_id_name(),
                            lock_value(&recorder).turn_number(),
                            &std::mem::take(&mut *lock_value(&host.costs.totals)),
                        );
                        *recorder
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = fresh;
                        history = History::new();
                        if let Some(notice) = attach_results(&mut history, &config.paths, &id) {
                            note(notice);
                        }
                        host.transcript_history_len
                            .store(0, std::sync::atomic::Ordering::Relaxed);
                        host.transcript
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clear();
                        *lock_value(&host.results) = None;
                        host.follow_session(&config.paths, &id, true);
                        lock_value(&host.continue_offer).take();
                        lock_value(&host.last_failed).take();
                        // It opens with the project and the goal as they are
                        // now; the same bytes when nothing changed.
                        host.leave_conversation(false);
                        host.rebuild_prefix();
                        // Approvals were given for the conversation that ended.
                        if let Ok(mut grants) = host.approvals.grants.lock() {
                            grants.clear();
                        }
                        // The context reading belongs to the conversation that
                        // just ended, so it is cleared rather than carried into
                        // a session that has sent nothing.
                        host.forget_context();
                        host.estimate_context(&history)?;
                        is_first_prompt = config.settings.session_titles;
                        note(format!("started session {id}"));
                    }
                    Handled::Fork => {
                        // The copy has the same history, so only the recorder
                        // changes: the turns that follow are saved to the copy,
                        // and the earlier session stays as it was.
                        host.settle_checkpoints();
                        let mut current = recorder
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let source = current.id();
                        let forked = current.fork(&config.paths).and_then(|id| {
                            let opened = Recorder::open(&config.paths, &id)?;
                            opened.set_workspace(&config.workspace)?;
                            Ok((id, opened))
                        });
                        match forked {
                            Ok((id, opened)) => {
                                let turns = opened.turn_number();
                                *current = opened;
                                drop(current);
                                lock_value(&host.costs.spending).open(
                                    (source.as_str(), turns),
                                    &lock_value(&host.costs.totals),
                                    (id.as_str(), turns),
                                    true,
                                );
                                host.follow_session(&config.paths, &id, true);
                                if let Some(notice) =
                                    attach_results(&mut history, &config.paths, &id)
                                {
                                    note(format!("{notice}\n"));
                                }
                                *lock_value(&host.results) = Some(history.result_store().clone());
                                note(format!(
                                    "forked into session {id}; session {source} is unchanged"
                                ));
                            }
                            Err(err) => {
                                drop(current);
                                note(format!("could not fork: {err}"));
                            }
                        }
                    }
                    Handled::Rewind(asked) => {
                        // What the last turn did to the files is about to be told.
                        host.settle_checkpoints();
                        let listed = session_log::user_messages(&lock_value(&recorder));
                        let chosen = match listed {
                            Err(err) => {
                                note(format!("could not rewind: {}", error_note(&err)));
                                None
                            }
                            Ok(messages) if messages.is_empty() => {
                                note(NOTHING_TO_REWIND.to_owned());
                                None
                            }
                            Ok(messages) => match parse_rewind(&asked) {
                                Err(usage) => {
                                    note(usage);
                                    None
                                }
                                Ok(Some(asked)) => named_rewind(&host, &messages, asked),
                                Ok(None) if !reader.is_active() => {
                                    note(rewind_list(&host, &messages).join("\n"));
                                    None
                                }
                                Ok(None) => choose_rewind(reader, &host, &sink.stream, &messages)?,
                            },
                        };
                        let fork = |index: usize| {
                            lock_value(&recorder)
                                .fork_before(&config.paths, index)
                                .map_err(|err| error_note(&err))
                        };
                        // Made before any file goes back, so that the files stay
                        // when the conversation cannot follow them.
                        let mut forked = None;
                        if let Some(choice) = &chosen
                            && let Some(turn) = choice.files_turn
                            && !restore_for_rewind(
                                reader,
                                &host,
                                &sink.stream,
                                turn,
                                choice.asked,
                                &mut || {
                                    forked = choice.conversation.map(|_| fork(choice.index));
                                    !matches!(forked, Some(Err(_)))
                                },
                            )?
                        {
                            match forked {
                                Some(Err(err)) => {
                                    host.commit_lines(&[format!("could not rewind: {err}")]);
                                }
                                Some(Ok(id)) => {
                                    let _ = std::fs::remove_dir_all(config.paths.session_dir(&id));
                                }
                                None => {}
                            }
                            return Ok(Step::Continue);
                        }
                        if chosen.is_some() {
                            host.hint_used(crate::hints::Hint::Rewind);
                        }
                        if let Some(RewindChoice {
                            index,
                            text,
                            conversation: Some(action),
                            files_turn,
                            ..
                        }) = chosen
                        {
                            let original = host.session_id_name();
                            let forked = forked
                                .unwrap_or_else(|| fork(index))
                                .and_then(|id| open_saved(&config.paths, id.as_str()));
                            match forked {
                                Err(err) => note(format!("could not rewind: {err}")),
                                Ok((key, loaded, resumed, state)) => {
                                    loaded.set_workspace(&config.workspace)?;
                                    let (_, results) = adopt_session(
                                        &host,
                                        &recorder,
                                        &mut history,
                                        &config.paths,
                                        &key,
                                        loaded,
                                        resumed,
                                        &state,
                                        true,
                                    )?;
                                    is_first_prompt = false;
                                    if let Some(notice) = results {
                                        note(format!("{notice}\n"));
                                    }
                                    match action {
                                        RewindAction::Edit => reader.replace(&text),
                                        RewindAction::Fork => reader.clear(),
                                    }
                                    let files = if files_turn.is_some() {
                                        ", and /redo there brings the files back"
                                    } else {
                                        ""
                                    };
                                    note(format!(
                                        "forked into session {key} before that message; /resume {original} returns{files}"
                                    ));
                                    if !reader.is_active() {
                                        note(format!("\nthat message was:\n{text}"));
                                    }
                                }
                            }
                        }
                    }
                    Handled::Undo => return Ok(Step::Restore(RestoreAsk::Undo)),
                    Handled::UndoConfirm => return Ok(Step::Restore(RestoreAsk::UndoConfirm)),
                    Handled::Redo => return Ok(Step::Restore(RestoreAsk::Redo)),
                    Handled::RedoConfirm => return Ok(Step::Restore(RestoreAsk::RedoConfirm)),
                    Handled::UndoPreview => {
                        let lines = host
                            .checkpoint_restore(RestoreAsk::Undo, true)
                            .unwrap_or_else(|| host.preview_undo());
                        flush_lines(&host, sink, &lines)?;
                        return Ok(Step::Continue);
                    }
                    Handled::Reload => {
                        host.rebuild_prefix();
                        history.freeze_pins();
                        host.forget_context();
                        note(
                            "instructions reloaded; the next request rebuilds the cached prefix"
                                .to_owned(),
                        );
                    }
                    Handled::Context => {
                        for row in context_view(&host, &history)? {
                            note(row);
                            note("\n".to_owned());
                        }
                    }
                    Handled::Compact => {
                        // Handled here because this closure already mutably
                        // borrows the conversation, and a second borrower would
                        // not compile for the right reason.
                        return compact_history(
                            &host,
                            &mut history,
                            sink,
                            reader,
                            gesture,
                            line_input,
                        );
                    }
                    Handled::CompactPreview => {
                        return preview_compaction(&host, &history, sink);
                    }
                    Handled::Aside(None) => note(aside::USAGE.to_owned()),
                    Handled::Aside(Some(question)) => {
                        match aside::prepare(&host, Some(&history), &question) {
                            Err(err) => note(error_note(&err)),
                            Ok(asked) if reader.is_active() => {
                                asked.send(&host.asides);
                                note(aside::ASKING.to_owned());
                            }
                            Ok(asked) => {
                                for entry in host.aside_entries(asked.ask()) {
                                    note(format!("{}\n", entry.text));
                                }
                            }
                        }
                    }
                    Handled::Pin(constraint) => {
                        if let Some(constraint) = constraint {
                            let mut candidate = history.clone();
                            if candidate.pin_constraint(&constraint)? {
                                recorder
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .pin_constraint(&constraint)?;
                                history = candidate;
                                host.queue_update(format!("Pinned constraint: {constraint}"));
                                host.forget_context();
                                host.estimate_context(&history)?;
                            }
                        }
                        if history.pinned_constraints().is_empty() {
                            note("no pinned constraints; usage: /pin <constraint>".to_owned());
                        } else {
                            note(format!(
                                "pinned constraints:\n{}",
                                history.pinned_constraints().join("\n")
                            ));
                        }
                    }
                    Handled::Resume(requested) => {
                        let chosen = match requested {
                            Some(id) => Some(id),
                            None if !reader.is_active() => {
                                let mut rows = session_log::list_scoped(
                                    &config.paths,
                                    Some(&config.workspace),
                                );
                                crate::overview::waiting_first(&mut rows);
                                let now = crate::overview::now_ms();
                                note(crate::overview::render(&rows, false, None, now));
                                note(format!("\n{RESUME_USAGE}"));
                                None
                            }
                            None => {
                                let stream = Arc::clone(&sink.stream);
                                let mut draw = |rows: &[String], caret: (u16, u16)| -> Result<()> {
                                    let painted = host.paint_in(
                                        Some(UiState::Menu),
                                        &[],
                                        None,
                                        rows,
                                        &[],
                                        &[],
                                        caret,
                                        false,
                                    )?;
                                    if !painted.is_empty() {
                                        let mut out = stream.lock().map_err(|_| {
                                            RuneError::new(
                                                ErrorCode::Internal,
                                                "the output lock was poisoned",
                                            )
                                        })?;
                                        out.write_all(&painted)?;
                                        out.flush()?;
                                    }
                                    Ok(())
                                };
                                match crate::resume_picker::pick_styled(
                                    reader,
                                    &mut draw,
                                    &config.paths,
                                    &config.workspace,
                                    &host.theme(),
                                    host.depth,
                                ) {
                                    Ok(chosen) => chosen,
                                    Err(err) => {
                                        note(error_note(&err));
                                        None
                                    }
                                }
                            }
                        };
                        let previous = host.session_id_name();
                        match chosen {
                            None => {}
                            Some(id) if id == previous => note(format!("already in session {id}")),
                            Some(id) => match open_saved(&config.paths, &id) {
                                Err(err) => note(err),
                                Ok((key, loaded, resumed, state)) => {
                                    let (entries, results) = adopt_session(
                                        &host,
                                        &recorder,
                                        &mut history,
                                        &config.paths,
                                        &key,
                                        loaded,
                                        resumed,
                                        &state,
                                        false,
                                    )?;
                                    // A resumed session keeps the title it was given.
                                    is_first_prompt = false;
                                    // Replayed only where the opening of a resumed
                                    // session would replay it.
                                    if reader.is_active() || host.accessible {
                                        flush_lines(&host, sink, &render_entries(&entries, &host))?;
                                    }
                                    if let Some(notice) = results {
                                        note(format!("{notice}\n"));
                                    }
                                    note(format!(
                                        "resumed session {key} ({}); /resume {previous} returns",
                                        state.title.as_deref().unwrap_or("untitled")
                                    ));
                                }
                            },
                        }
                    }
                    Handled::Rename(title) => {
                        // The input loop and stream observer share one recorder;
                        // its lock serializes every write to the session log.
                        recorder
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .set_title(&session_log::derive_title(&title))?;
                        host.set_title_state("idle");
                        note(format!("renamed this session to {title}"));
                    }
                    Handled::Goal(request) => {
                        let mut recorder = recorder
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let mut refused = false;
                        if let Some(request) = request {
                            if let Some(objective) = &request.objective {
                                if let Some(budget) = request.budget {
                                    recorder.set_budgeted_objective(objective, budget)?;
                                } else {
                                    recorder.set_objective(objective)?;
                                }
                                host.queue_update(crate::ask::objective_update(objective));
                            }
                            refused = request.judge && recorder.objective().is_none();
                            host.goal_judge.store(
                                request.judge && !refused,
                                std::sync::atomic::Ordering::Relaxed,
                            );
                        }
                        if refused {
                            note(GOAL_JUDGE_USAGE.to_owned());
                        } else {
                            note(recorder.objective().map_or_else(
                                || "no active objective".to_owned(),
                                |objective| format!("active objective: {objective}"),
                            ));
                            if let Some((budget, tokens)) = recorder.objective_budget() {
                                note(format!(
                                    "\nobjective tokens: {tokens}/{budget}; {} remaining",
                                    budget.saturating_sub(tokens)
                                ));
                            }
                            if recorder.objective().is_some()
                                && host.goal_judge.load(std::sync::atomic::Ordering::Relaxed)
                            {
                                note("\njudge: on".to_owned());
                            }
                        }
                    }
                    // Without a connection there is nothing to set it on, and
                    // another provider's model needs the loop to move there.
                    Handled::SetModel(model)
                        if !host.setup.is_connected()
                            || model_picker::is_elsewhere(&host, &config, &model) =>
                    {
                        return Ok(Step::UseModel(model));
                    }
                    Handled::SetModel(model) => {
                        // Named inline, so no listing describes it; a window no
                        // other source states leaves the one in force.
                        let resolved =
                            crate::model_limits::resolve(&settings, &config.paths, &model, None);
                        host.set_model(&model, resolved.context_window, resolved.max_output);
                        lock_value(&host.model_vision).take();
                        note(format!("model set to {}", host.model_name()));
                    }
                    Handled::Effort(requested) => note(set_effort(&host, requested.as_deref())),
                    Handled::Agent(requested) => note(set_agent(
                        &host,
                        &settings,
                        &config.paths,
                        requested.as_deref(),
                    )),
                    Handled::Permissions(requested) => {
                        note(set_permissions(&host, requested.as_deref()));
                    }
                    Handled::Budget(requested) => note(set_budget(&host, requested.as_deref())),
                    Handled::Network(requested) => note(set_network(&host, requested.as_deref())),
                    Handled::Mcp(Some(requested)) if requested.starts_with("login ") => {
                        let name = requested.trim_start_matches("login ").trim();
                        note(mcp_login(
                            &host,
                            &settings,
                            &config.paths,
                            &config.workspace,
                            name,
                        ));
                    }
                    Handled::Mcp(requested) => {
                        note(mcp_command(&host.mcp_panel, requested.as_deref()));
                    }
                    Handled::StatusLine(requested) => {
                        note(set_statusline(&host, requested.as_deref()));
                    }
                    Handled::Plan(argument) => {
                        let leave = argument.as_deref() == Some("off");
                        host.planning
                            .store(!leave, std::sync::atomic::Ordering::Relaxed);
                        if leave {
                            note("plan mode is off; changes and commands may run again".to_owned());
                        } else {
                            note(
                                "plan mode is on: only reads and plan updates run; /plan off to act on the plan"
                                    .to_owned(),
                            );
                            if let Some(task) = argument {
                                reader.replace(&task);
                            }
                        }
                    }
                    Handled::ClearHistory => {
                        // Forgetting is reported, because a silent success would
                        // leave the user unsure whether anything was removed.
                        match history_file.as_mut() {
                            Some(history) => {
                                let _ = history.clear();
                                note("forgot every recorded prompt".to_owned());
                            }
                            None => note("no prompt history is available".to_owned()),
                        }
                    }
                    // Expanded text goes to the composer for review, never
                    // straight to the model: a template with a wrong argument
                    // should be visible before it is sent.
                    Handled::Expand { text, model } => {
                        // Reported once per session, so a command used often
                        // does not repeat what it already said.
                        let ignored = commands
                            .commands
                            .iter()
                            .find(|command| command.name == name)
                            .and_then(rune_context::commands::Command::ignored_notice);
                        if let Some(line) = ignored
                            && lock_value(&host.ignored_reported).insert(name.clone())
                        {
                            host.transcript
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .push(Entry::notice(&line));
                            note(format!("{line}\n"));
                        }
                        let active = reader.is_active();
                        note(expand_into_draft(
                            reader,
                            active,
                            &name,
                            &text,
                            model.as_deref(),
                        ));
                        if let Some(model) = model {
                            *lock_value(&host.pending_model) = Some(model);
                        }
                    }
                    Handled::Continue => {}
                }
                let lines = output_lines(&captured);
                flush_lines(&host, sink, &lines)?;
                Ok(Step::Continue)
            }
            Input::Prompt(text) => {
                // Enter on an empty draft after a resume continues the turn
                // that stopped; any message sent instead withdraws the offer.
                let offered = lock_value(&host.continue_offer).take();
                let continuing = offered.filter(|_| text.trim().is_empty());
                let retry_text = text.clone();
                // Images are read before anything is sent, so a bad file
                // keeps the draft and sends nothing.
                let image_files = std::mem::take(&mut *lock_value(&host.drafts.pending_images));
                let attached = if image_files.is_empty() {
                    None
                } else {
                    let count = u64::try_from(image_files.len()).unwrap_or(u64::MAX);
                    let first = host
                        .next_image
                        .fetch_add(count, std::sync::atomic::Ordering::Relaxed);
                    match crate::attachments::Attachments::read_from(&image_files, first) {
                        Ok(attached) => Some(attached),
                        Err(err) => {
                            reader.replace(&text);
                            return report(&host, sink, &error_note(&err));
                        }
                    }
                };
                // Held for the whole arm, so every way the turn ends puts the
                // session model back.
                let pending = lock_value(&host.pending_model).take();
                let _turn_model = pending.map(|model| TurnModel::apply(&host, &model));
                if let Some(stop) = continuing {
                    let notice = if stop == crate::continue_turn::StopPoint::Refused {
                        let model = host.model_name();
                        Entry::notice(format!("sending the same message to {model}"))
                    } else {
                        Entry::notice(CONTINUING_TURN)
                    };
                    let echo = host.entry_rows(std::slice::from_ref(&notice));
                    let (prompt_row, caret) = host.idle_prompt();
                    let painted = host.paint(&echo, None, &prompt_row, &[], caret)?;
                    sink.write_all(&painted)?;
                    sink.flush()?;
                    host.transcript
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(notice);
                    // The turn goes on with what the user asked when it began.
                    let asked = lock_value(&recorder).asked();
                    host.review.begin_turn(asked.as_deref().unwrap_or_default());
                    crate::continue_turn::begin(&mut history, &host, stop);
                } else {
                    // The submitted line is committed to the flow before the turn
                    // runs, so what the user typed stays on screen once the reply
                    // replaces the region it was typed in.
                    let shown = lock_value(&host.drafts.echo_as)
                        .take()
                        .unwrap_or_else(|| text.clone());
                    let echo = host.echo_rows(&shown);
                    // `/init` is typed, and the prompt it sends is Rune's.
                    let command = (shown != text).then_some(shown);
                    // The typed line is committed and an empty input row is drawn
                    // under it, so the caret has its own row from the moment the
                    // line is submitted rather than only once streaming starts.
                    let (prompt_row, caret) = host.idle_prompt();
                    let painted = host.paint(&echo, None, &prompt_row, &[], caret)?;
                    sink.write_all(&painted)?;
                    sink.flush()?;
                    host.hint_shown
                        .store(false, std::sync::atomic::Ordering::Relaxed);
                    if names_a_file_without_a_mention(&text) {
                        host.offer_hint(crate::hints::Hint::Mention);
                    }

                    // Recorded before the turn runs, so a prompt that is interrupted
                    // or blocked is still recallable.
                    if let Some(history) = history_file.as_mut() {
                        let entry = crate::prompt_history::Entry::new(text.clone()).located(
                            &config.workspace,
                            recorder
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .id()
                                .as_str(),
                        );
                        let _ = history.record(entry);
                    }
                    let mut typed = text.clone();
                    // A fresh token: the last turn's may still be cancelled.
                    let (text, hook_context) = match host
                        .with_event_hooks(&Cancellation::new(), |hooks| hooks.user_prompt(&text))
                    {
                        crate::hooks::PromptOutcome::Send(context) => (text, context),
                        crate::hooks::PromptOutcome::Rewritten {
                            prompt,
                            by,
                            context,
                        } => {
                            // The model is sent the hook's text, so the user is
                            // told it differs from what they typed.
                            host.checkpoint_notice(format!("hook {by} rewrote the prompt"));
                            typed = turn::words_left(&typed, &text, &prompt);
                            (prompt, context)
                        }
                        crate::hooks::PromptOutcome::Blocked { hook, reason } => {
                            return report(
                                &host,
                                sink,
                                &format!("prompt blocked by hook {hook}: {reason}"),
                            );
                        }
                    };
                    if is_first_prompt {
                        recorder
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .set_title(&session_log::derive_title(&text))?;
                        is_first_prompt = false;
                    }
                    // What a hook, the harness or `!` output adds below is not
                    // the user's, so a reviewer is told only this.
                    host.review.begin_turn(&typed);
                    // Changes since the last request ride on this message, so
                    // the prefix the provider has cached stays as it was.
                    host.watch_before_prompt();
                    let updates = host.take_updates();
                    recorder
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .user_message(&text)?;
                    if command.is_some() || typed != text {
                        lock_value(&recorder).typed(command.as_deref().unwrap_or(&typed))?;
                    }
                    // The notes are journaled apart from the user's words, so a
                    // resumed session rebuilds this exact message.
                    let at = u64::try_from(history.len()).unwrap_or(u64::MAX);
                    let mut composed = text.clone();
                    if let Some(context) = hook_context {
                        composed = format!("{composed}\n\n{context}");
                        host.journal(&turn::JournalEntry::Note {
                            at,
                            placement: turn::NotePlacement::PromptSuffix,
                            text: context,
                        });
                    }
                    if let Some(shell) = host.take_user_shell() {
                        composed = format!("{shell}\n\n{composed}");
                        host.journal(&turn::JournalEntry::Note {
                            at,
                            placement: turn::NotePlacement::PromptPrefix,
                            text: shell,
                        });
                    }
                    if !updates.is_empty() {
                        let update = turn::context_update(&updates);
                        composed = format!("{composed}\n\n{update}");
                        host.journal(&turn::JournalEntry::Note {
                            at,
                            placement: turn::NotePlacement::PromptSuffix,
                            text: update,
                        });
                    }
                    if host.planning.load(std::sync::atomic::Ordering::Relaxed) {
                        composed = format!("{PLAN_MODE_NOTE}\n\n{composed}");
                        host.journal(&turn::JournalEntry::Note {
                            at,
                            placement: turn::NotePlacement::PromptPrefix,
                            text: PLAN_MODE_NOTE.to_owned(),
                        });
                    }
                    match &attached {
                        Some(attached) => {
                            lock_value(&host.images).extend(
                                attached
                                    .data()
                                    .iter()
                                    .map(|(id, data)| (*id, Arc::clone(data))),
                            );
                            let mut parts =
                                vec![rune_net::message::ContentPart::Text { text: composed }];
                            parts.extend(attached.parts());
                            history.push_user_parts(parts);
                        }
                        None => {
                            history.push_user(composed);
                        }
                    }
                    host.transcript
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(Entry::user(text));
                }
                // The turn runs on its own thread so this one keeps reading
                // keys. A turn that ran inline made the keyboard dead for as
                // long as the model took, which is the difference between
                // correcting a long turn and waiting it out.
                host.transcript_history_len
                    .store(history.len(), std::sync::atomic::Ordering::Relaxed);
                host.asides.forget();
                let turn_number = {
                    let mut recorder = recorder
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    recorder.begin_turn()?;
                    recorder.current_turn()
                };
                let totals = lock_value(&host.costs.totals).clone();
                lock_value(&host.costs.spending).turn_begins(turn_number, totals);
                if let Some(checkpoints) = &host.undo.checkpoints {
                    checkpoints.turn_started(turn_number);
                }
                host.show_checkpoint_notices();
                host.show_hook_notices();
                let steered = if let Some(input) = line_input {
                    run_turn_accessible(&mut history, &host, input)
                } else {
                    let turn_commands = TurnCommands {
                        commands: &commands,
                        provider: &provider_name,
                        endpoint: &endpoint_url,
                        workspace: &config.workspace,
                        paths: &config.paths,
                    };
                    run_turn_steerable(&mut history, &host, reader, gesture, &turn_commands)
                };
                host.absorb_helper_usage();
                recorder
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .check_journal()?;
                // A correction the turn took in is part of the conversation the
                // model saw, so a resumed session must see it too. Those
                // written as they were applied are not written again.
                {
                    let recorder = recorder
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    for correction in steered.applied.iter().skip(recorder.corrections_written()) {
                        recorder.user_message(correction)?;
                    }
                }
                let cost = host.settle_main_usage();
                // A provider that declines ends its answer like any other, and
                // nothing was done: the exchange failed, for a reason to name.
                let refusal = lock_value(&host.refusal).take();
                let settled = steered
                    .outcome
                    .and_then(|outcome| match outcome.stop_reason {
                        StopReason::Refused | StopReason::ContentFilter => {
                            Err(rune_net::error::refusal(refusal.as_deref()))
                        }
                        _ => Ok(outcome),
                    });
                let outcome = match settled {
                    Ok(outcome) => {
                        lock_value(&host.last_failed).take();
                        outcome
                    }
                    // A cancelled or failed turn ends that exchange, not the
                    // session. Cancelling is something the keyboard offers while
                    // a turn runs, so ending the session for it would make the
                    // gesture indistinguishable from quitting. A pipe keeps the
                    // failure, because a script reads it from the exit status.
                    Err(err) => {
                        let partial = host.partial_answer();
                        // Save before clearing the live answer or reporting
                        // the boundary, just as for a completed exchange.
                        if err.code() == ErrorCode::Cancelled {
                            recorder
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .cancelled_turn(&partial)?;
                        } else {
                            recorder
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .failed_turn(&partial, &err)?;
                            host.notify("turn_failed", &format!("turn failed: {}", err.message()));
                        }
                        if let Some(checkpoints) = &host.undo.checkpoints {
                            checkpoints.turn_finished(turn_number);
                        }
                        let history_start = host
                            .transcript_history_len
                            .load(std::sync::atomic::Ordering::Relaxed)
                            .min(history.len());
                        let limited = rune_net::error::is_limit(&err);
                        let refused = limited || rune_net::error::is_refusal(&err);
                        if refused {
                            // What a refused request began to answer is no part of
                            // the conversation, so the same request can go out again.
                            while history.len() > history_start
                                && history.turns().last().is_some_and(|turn| {
                                    turn.role == rune_net::message::Role::Assistant
                                })
                            {
                                history.truncate_to(history.len().saturating_sub(1));
                            }
                        } else {
                            retain_partial_answer(&mut history, history_start, &partial);
                        }
                        host.capture_history(&history);
                        {
                            let mut transcript = host
                                .transcript
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if let Some(diagnostic) = &steered.diagnostic {
                                transcript.push(Entry::notice(diagnostic));
                            }
                            transcript.push(Entry::notice(err.message()));
                        }
                        if !reader.is_active() && !host.accessible {
                            return Err(err);
                        }
                        host.set_progress(2);
                        host.set_title_state("idle");
                        let how = if err.code() == ErrorCode::Cancelled {
                            "finished"
                        } else {
                            "failed"
                        };
                        host.notify_turn_end(reader.focus(), host.turn_elapsed(), how);
                        let lines = report_failed_turn(
                            &err,
                            &host,
                            steered.diagnostic.as_deref(),
                            &provider_name,
                        );
                        let recovery = if err.code() == ErrorCode::Cancelled {
                            Recovery::None
                        } else {
                            go_on::recovery_here(&host, &err, &provider_name)
                        };
                        // Another model of the same provider has the same limit.
                        let elsewhere = match &recovery {
                            Recovery::Limit { others, .. } => !others.is_empty(),
                            _ => false,
                        };
                        // A continued turn has no message to send again;
                        // what it did is saved, so a resume can continue it.
                        *lock_value(&host.last_failed) =
                            (!retry_text.is_empty()).then(|| (retry_text.clone(), recovery));
                        host.clear_events();
                        host.clear_streaming();
                        host.clear_provider_retry();
                        close_turn(&host, sink, reader, &lines, None, &steered.unsent, true)?;
                        if refused {
                            *lock_value(&host.continue_offer) =
                                Some(crate::continue_turn::StopPoint::Refused);
                            if elsewhere || !limited {
                                return Ok(Step::AnotherModel { elsewhere });
                            }
                        }
                        return Ok(Step::Continue);
                    }
                };
                // The turn is recorded before it is reported, so a session that
                // dies while rendering still has its exchange on disk.
                recorder
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .turn(&outcome)?;
                host.notify("turn_finished", "turn finished");
                if let Some(checkpoints) = &host.undo.checkpoints {
                    checkpoints.turn_finished(turn_number);
                }
                host.capture_history(&history);
                host.record_context_usage(&history, &outcome.last_request)?;
                let elapsed = host
                    .turn_started
                    .lock()
                    .ok()
                    .and_then(|started| *started)
                    .map(|started| started.elapsed());
                let tool_calls = lock_value(&host.events)
                    .iter()
                    .filter(|event| matches!(event, Event::ToolStarted { .. }))
                    .count();
                host.clear_events();
                // The streamed text has been superseded by the finished turn,
                // so it is taken before the render that replaces it; only the
                // last step's reasoning is still unprinted.
                let reasoning = host
                    .take_narration()
                    .into_iter()
                    .find(|entry| entry.speaker == transcript::Speaker::Reasoning)
                    .map(|entry| entry.text)
                    .unwrap_or_default();
                // A finished turn is printed once and becomes part of the
                // terminal's own scrollback, so it stays readable with the
                // terminal's search and copy. Nothing else writes to the
                // terminal: the region below is redrawn in place.
                host.set_progress(0);
                host.set_title_state("idle");
                host.notify_turn_end(reader.focus(), elapsed.unwrap_or_default(), "finished");
                let mut lines = report_turn(&outcome, &host, &reasoning)?;
                let proof = crate::proof::of_turn(&outcome, host.context.workspace());
                if host.accessible
                    && let Some(segments) = summary_segments(
                        &outcome,
                        elapsed,
                        cost,
                        plan_progress(&history),
                        usize::MAX,
                        true,
                    )
                {
                    // Every segment, since nothing has to fit a width.
                    let text = segments
                        .into_iter()
                        .map(|segment| segment.text)
                        .collect::<Vec<_>>()
                        .join(", ");
                    lines.push(format!("Summary: {}", transcript::sanitize(&text)));
                    if let Some(proof) = &proof {
                        lines.push(format!("Summary: {}", transcript::sanitize(proof)));
                    }
                }
                if !host.accessible
                    && let Some(segments) = summary_segments(
                        &outcome,
                        elapsed,
                        cost,
                        plan_progress(&history),
                        usize::from(host.width()),
                        host.ascii,
                    )
                {
                    let theme = host.theme();
                    let dim = theme.sgr(Slot::Dim, host.depth);
                    let reset = rune_term::engine::Style::RESET;
                    let summary = segments
                        .iter()
                        .map(|segment| match segment.slot {
                            Some(slot) => {
                                format!("{}{}{dim}", theme.sgr(slot, host.depth), segment.text)
                            }
                            None => segment.text.clone(),
                        })
                        .collect::<Vec<_>>()
                        .join(summary_separator(host.ascii));
                    let mut rows = vec![format!("{dim}  {summary}{reset}")];
                    if let Some(proof) = &proof {
                        rows.push(host.proof_row(proof, outcome.verification));
                    }
                    lines.extend(host.spaced(RowKind::Summary, &rows));
                }
                let activity = if host.accessible {
                    None
                } else {
                    SessionHost::activity_line(&outcome)
                };
                if outcome.stop_reason != StopReason::Cancelled {
                    host.start_warming();
                }
                close_turn(
                    &host,
                    sink,
                    reader,
                    &lines,
                    activity.as_deref(),
                    &steered.unsent,
                    steered.interrupted || steered.failed,
                )?;
                if tool_calls >= TRANSCRIPT_HINT_CALLS {
                    host.offer_hint(crate::hints::Hint::Transcript);
                }
                if lock_value(&recorder).current_turn() >= REWIND_HINT_TURNS {
                    host.offer_hint(crate::hints::Hint::Rewind);
                }
                Ok(Step::Continue)
            }
            Input::Shell(ref command) | Input::LocalShell(ref command) => {
                let carry = matches!(input, Input::Shell(_));
                if command.is_empty() {
                    let usage = if carry {
                        "usage: !<command>"
                    } else {
                        "usage: !!<command>"
                    };
                    flush_lines(&host, sink, &[String::from(usage)])?;
                    return Ok(Step::Continue);
                }
                let shown = format!("{} {command}", if carry { "!" } else { "!!" });
                let echo = host.echo_rows(&shown);
                let (prompt_row, caret) = host.idle_prompt();
                let painted = host.paint(&echo, None, &prompt_row, &[], caret)?;
                sink.write_all(&painted)?;
                sink.flush()?;
                host.transcript
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(Entry::user(shown));
                let job = |_: &mut History| {
                    host.run_user_shell(command, carry);
                    Ok(())
                };
                let steered = if let Some(input) = line_input {
                    run_accessible(&mut history, &host, input, job)
                } else {
                    run_steerable(&mut history, &host, reader, gesture, None, job)
                };
                host.clear_events();
                let mut lines: Vec<String> = steered.diagnostic.into_iter().collect();
                if let Err(err) = &steered.outcome {
                    lines.push(err.message().to_owned());
                }
                close_turn(
                    &host,
                    sink,
                    reader,
                    &lines,
                    None,
                    &steered.unsent,
                    steered.interrupted || steered.failed,
                )?;
                Ok(Step::Continue)
            }
            Input::Memory(note) => {
                if note.is_empty() {
                    flush_lines(&host, sink, &[String::from("usage: # <note>")])?;
                    return Ok(Step::Continue);
                }
                flush_lines(&host, sink, &[format!("add to AGENTS.md: - {note}")])?;
                let question = "add to AGENTS.md? y/n";
                let confirmed = if let Some(input) = line_input {
                    host.show(&transcript::append_lines(&transcript::accessible_lines(&[
                        Entry::notice(question),
                    ])));
                    input.next_line()?.is_some_and(|line| {
                        let line = line.trim();
                        line.eq_ignore_ascii_case("y") || line.eq_ignore_ascii_case("yes")
                    })
                } else {
                    confirm_choice(reader, &host, &sink.stream, question)?
                };
                let reply = if confirmed {
                    match append_memory_note(&config.workspace, &note) {
                        Ok(path) => {
                            host.queue_update(format!(
                                "The user added a note to AGENTS.md: {note}"
                            ));
                            lock_value(&host.prefix.watched).refresh(&path);
                            String::from("added to AGENTS.md")
                        }
                        Err(err) => err.message().to_owned(),
                    }
                } else {
                    String::from("AGENTS.md unchanged")
                };
                flush_lines(&host, sink, &[reply])?;
                Ok(Step::Continue)
            }
            Input::Empty => Ok(Step::Continue),
        }
    };

    // A newer release is named once, from the last check or from the one
    // started now in the background; a terminal session only, never offline.
    let looks_for_upgrades = looks_for_upgrades
        && keyed
        && !config.settings.offline
        && config.settings.auto_upgrade != AutoUpgrade::Off;
    let mut upgrade_check = looks_for_upgrades
        .then(|| crate::upgrade::start_check(&config.paths))
        .flatten();
    let mut upgrade_notice = looks_for_upgrades
        .then(|| crate::upgrade::recorded_latest(&config.paths))
        .flatten()
        .and_then(|latest| crate::upgrade::notice(&latest));
    let mut upgrade_named = false;

    // Set when the session goes on with another connection instead of ending.
    let mut moving: Option<Box<reconnect::Destination>> = None;
    let reason = if keyed {
        // Each keystroke redraws the prompt, so the line and the cursor follow
        // what was typed rather than waiting for the terminal to decide the
        // line is finished.
        let mut reason = ExitReason::EndOfInput;
        loop {
            write_sequence(&out, crate::program_resume::report(&host.session_id_name()));
            if !upgrade_named {
                if upgrade_notice.is_none()
                    && upgrade_check
                        .as_ref()
                        .is_some_and(std::thread::JoinHandle::is_finished)
                {
                    upgrade_notice = upgrade_check
                        .take()
                        .and_then(|check| check.join().ok().flatten())
                        .and_then(|latest| crate::upgrade::notice(&latest));
                }
                if let Some(text) = upgrade_notice.take() {
                    upgrade_named = true;
                    let dim = host.theme().sgr(Slot::Dim, host.depth);
                    host.commit_lines(&[styled(&dim, &text)]);
                }
            }
            // A message queued during the last turn starts the next one by
            // itself. A turn that failed or was interrupted has already put
            // the queue back in the draft, so nothing is left here then.
            let next = || lock_value(&host.lanes.queued).pop_front();
            let input = if let Some(text) = retry_next.take() {
                Input::Prompt(text)
            } else if std::mem::take(&mut pick_first) {
                setup::pick_model()
            } else if let Some(input) = setup::send_held(&host, &mut reader) {
                input
            } else if let Some(message) = next() {
                *lock_value(&host.drafts.pending_images) = message.files();
                Input::parse(&message.text)
            } else {
                match await_submission(
                    &completions,
                    &mut reader,
                    &host,
                    &out,
                    RecordedPrompts {
                        here: &recall,
                        all: &everywhere,
                    },
                    &completion_context,
                    &completion_limits,
                )? {
                    Some(input) => input,
                    None => break,
                }
            };
            if !host.can_send() && setup::needs_connection(&input) {
                setup::hold_input(&host, &mut reader, input);
                pick_first = host.setup.is_connected();
                continue;
            }
            let mut sink = LockedSink {
                stream: Arc::clone(&out),
            };
            match handle_input(
                input,
                &mut sink,
                &mut history_file,
                &mut reader,
                &mut cancellation_gesture,
                None,
            )? {
                Step::Exit => {
                    reason = ExitReason::Requested;
                    break;
                }
                Step::PickModel | Step::UseModel(_) if !host.setup.is_connected() => {
                    host.setup.open(None);
                }
                Step::PickModel => {
                    match model_picker::choose(&mut reader, &host, &out, &config, false)? {
                        // A message that waited for the model is a draft again.
                        model_picker::Picked::Nothing => host.setup.release(),
                        model_picker::Picked::Here => {}
                        model_picker::Picked::Add => host.setup.open_again(),
                        model_picker::Picked::Elsewhere(after) => {
                            moving = follow(&host, &mut sink, after)?;
                        }
                    }
                }
                Step::AnotherModel { elsewhere } => {
                    let next = go_on::offer(&mut reader, &host, &out, &config, elsewhere)?;
                    if let Some(after) = next.after {
                        moving = follow(&host, &mut sink, after)?;
                    }
                    if next.send {
                        retry_next = Some(String::new());
                    }
                }
                Step::UseModel(model) => {
                    let after = model_picker::named_elsewhere(&host, &config, &model);
                    if let Some(after) = after {
                        moving = follow(&host, &mut sink, after)?;
                    }
                }
                Step::Retry(text) => retry_next = Some(text),
                Step::Connect(None) => host.setup.open_again(),
                Step::Connect(Some(name)) => {
                    let after = setup::connect(&mut reader, &host, &out, &config, &name)?;
                    moving = follow(&host, &mut sink, after)?;
                    if moving.is_some()
                        && !host.setup.is_holding()
                        && let Some(text) = host.failed_message()
                        && confirm_choice(
                            &mut reader,
                            &host,
                            &out,
                            "retry the failed message now?",
                        )?
                    {
                        retry_next = Some(text);
                    }
                }
                Step::PickTheme => {
                    let line = choose_theme(&mut reader, &host, &out, &config.paths)?;
                    if let Some(line) = line {
                        flush_lines(&host, &mut sink, &[line])?;
                    }
                }
                Step::Tasks => {
                    let lines = choose_task(&mut reader, &host, &out)?;
                    flush_lines(&host, &mut sink, &lines)?;
                }
                Step::Restore(ask) => {
                    report_undo(&host, &mut sink, ask)?;
                }
                Step::Continue => {}
            }
            if moving.is_some() {
                break;
            }
            // Re-read so a prompt submitted above is recallable with the up
            // arrow. The file is the source of truth, so it is read rather than
            // appended to a copy that could drift from it.
            recall = recorded_prompts(history_file.as_ref(), &config.workspace);
            everywhere = all_prompts(history_file.as_ref());
        }
        reason
    } else if config.accessible {
        // The numbered questions start by themselves, as the card does.
        let mut connect_first = !config.connected;
        loop {
            let input = if let Some(text) = retry_next.take() {
                Input::Prompt(text)
            } else if std::mem::take(&mut connect_first) {
                Input::Command {
                    name: "connect".to_owned(),
                    arguments: String::new(),
                }
            } else if let Some(text) = setup::held_line(&host) {
                Input::Prompt(text)
            } else {
                host.show(&transcript::append_lines(&[
                    "Input: enter a prompt or slash command".to_owned(),
                ]));
                let Some(line) = source.next_line()? else {
                    break ExitReason::EndOfInput;
                };
                if line.trim() == "/cancel" {
                    host.show(&transcript::append_lines(&transcript::accessible_lines(&[
                        Entry::notice("no turn is running"),
                    ])));
                    continue;
                }
                Input::parse(&line)
            };
            if !host.can_send() && setup::needs_connection(&input) {
                if let Input::Prompt(text) = &input {
                    host.setup.hold(text, true);
                    host.show(&transcript::append_lines(&transcript::accessible_lines(&[
                        Entry::notice("your message is kept until a provider is connected"),
                    ])));
                }
                connect_first = true;
                continue;
            }
            let mut sink = LockedSink {
                stream: Arc::clone(&out),
            };
            match handle_input(
                input,
                &mut sink,
                &mut history_file,
                &mut reader,
                &mut cancellation_gesture,
                Some(&mut *source),
            )? {
                Step::Exit => break ExitReason::Requested,
                Step::Restore(ask) => report_undo(&host, &mut sink, ask)?,
                Step::Retry(text) => retry_next = Some(text),
                Step::Connect(provider) => {
                    let after =
                        setup::connect_by_number(&host, &mut *source, &config, provider.as_deref());
                    moving = follow(&host, &mut sink, after)?;
                }
                Step::PickModel => {
                    flush_lines(&host, &mut sink, &model_picker::as_lines(&host, &config))?;
                }
                Step::UseModel(model) => {
                    let after = model_picker::named_elsewhere(&host, &config, &model);
                    if let Some(after) = after {
                        moving = follow(&host, &mut sink, after)?;
                    } else {
                        flush_lines(&host, &mut sink, &[CONNECT_FIRST.to_owned()])?;
                    }
                }
                Step::PickTheme => {
                    flush_lines(&host, &mut sink, &[THEME_USAGE.to_owned()])?;
                }
                Step::Tasks => {
                    flush_lines(&host, &mut sink, &task_list(&host))?;
                }
                // What helps was said with the failure.
                Step::AnotherModel { .. } | Step::Continue => {}
            }
            if moving.is_some() {
                break ExitReason::Requested;
            }
        }
    } else {
        let mut shell = Shell::new(&mut *source);
        // A pipe has no keystrokes to drive a picker, so a model change is
        // reported instead of silently doing nothing.
        shell.run(|input| {
            let mut sink = LockedSink {
                stream: Arc::clone(&out),
            };
            match handle_input(input, &mut sink, &mut history_file, &mut reader, &mut cancellation_gesture, None)? {
                Step::Exit => Ok(Action::Exit),
                Step::AnotherModel { .. } | Step::Continue => Ok(Action::Continue),
                Step::Restore(ask) => {
                    report_undo(&host, &mut sink, ask)?;
                    Ok(Action::Continue)
                }
                Step::PickModel => {
                    let _ = writeln!(
                        sink,
                        "a model picker needs a terminal; use /model <id> and run `rune models` to list ids"
                    );
                    Ok(Action::Continue)
                }
                Step::PickTheme => {
                    let _ = writeln!(sink, "{THEME_USAGE}");
                    Ok(Action::Continue)
                }
                Step::Tasks => {
                    for line in task_list(&host) {
                        let _ = writeln!(sink, "{line}");
                    }
                    Ok(Action::Continue)
                }
                Step::Retry(text) => {
                    match handle_input(
                        Input::Prompt(text),
                        &mut sink,
                        &mut history_file,
                        &mut reader,
                        &mut cancellation_gesture,
                        None,
                    )? {
                        Step::Exit => Ok(Action::Exit),
                        _ => Ok(Action::Continue),
                    }
                }
                Step::UseModel(_) => {
                    let _ = writeln!(sink, "changing the provider needs a terminal; run `rune connect`");
                    Ok(Action::Continue)
                }
                Step::Connect(_) => {
                    let _ = writeln!(sink, "connecting needs a terminal; run `rune connect`");
                    Ok(Action::Continue)
                }
            }
        })?
    };

    host.stop_warming();
    host.absorb_helper_usage();

    if let Some(to) = moving {
        // The session goes on, so its end hooks do not run.
        session_end.reason = None;
        drop(session_end);
        let live = Live {
            reader,
            source,
            out,
            keyed,
            limits,
            recorder,
            history,
            history_file,
            commands,
            is_first_prompt,
            retry_next,
            looks_for_upgrades,
            config,
            host,
        };
        return Ok(Ended::Moved(Box::new(live), to));
    }

    write_sequence(&out, crate::program_resume::clear().filter(|_| keyed));
    // The region is removed before the session ends, so the shell that started
    // it continues on a screen that is not half a frame.
    let cleared = host.clear_region()?;
    if !cleared.is_empty()
        && let Ok(mut sink) = out.lock()
    {
        let _ = sink.write_all(&cleared);
        let _ = sink.flush();
    }

    session_end.reason = Some("exit");
    Ok(Ended::Left(reason.exit_code()))
}

/// Said when a model is named while there is no provider to use it on.
const CONNECT_FIRST: &str = "no provider is connected; /connect sets one up";

/// Does what a request to connect led to: says why nothing changed, shows the
/// card again, or hands over the connection to go on with.
fn follow(
    host: &SessionHost,
    sink: &mut LockedSink,
    after: reconnect::After,
) -> Result<Option<Box<reconnect::Destination>>> {
    match after {
        reconnect::After::Stay(lines) => flush_lines(host, sink, &lines)?,
        reconnect::After::Card(problem) => host.setup.open(problem),
        reconnect::After::Move(to) => return Ok(Some(to)),
    }
    Ok(None)
}

/// Said when `/connect` changed nothing.
const CONNECTION_UNCHANGED: &str = "connection unchanged";

/// One tip per session start, in turn. Each names a feature that exists.
const TIPS: &[&str] = &[
    "@ mentions a file; tab completes it",
    "tab queues a message while a turn runs; enter steers it",
    "ctrl-o opens the full transcript; / searches it",
    "esc twice on an empty prompt rewinds to an earlier message",
    "shift-tab cycles ask, auto and plan",
    "! runs a shell command; # adds a note to AGENTS.md",
    "/copy code copies the last code block",
    "? on an empty prompt shows every key",
];

/// The opening line under `session {id}`: version, model, mode and the
/// workspace with the home directory as `~`.
fn version_row(
    version: &str,
    model: &str,
    mode: &str,
    workspace: &Utf8Path,
    home: Option<&Utf8Path>,
    ascii: bool,
) -> String {
    // A Windows path keeps its backslashes after the `~`, so the row never
    // mixes the two separators.
    let separator = if workspace.as_str().contains('\\') {
        '\\'
    } else {
        '/'
    };
    let place = home
        .and_then(|home| workspace.strip_prefix(home).ok())
        .map_or_else(
            || workspace.to_string(),
            |rest| {
                if rest.as_str().is_empty() {
                    "~".to_owned()
                } else {
                    format!("~{separator}{rest}")
                }
            },
        );
    let dot = if ascii { "-" } else { "\u{b7}" };
    format!("rune {version} {dot} {model} {dot} {mode} {dot} {place}")
}

/// The opening rows: `session {id}`, then, with the banner on, the version
/// line and a tip, both in `dim`.
fn intro_rows(session: String, about: Option<String>, tip: Option<&str>, dim: &str) -> Vec<String> {
    let mut rows = vec![session];
    rows.extend(about.map(|about| styled(dim, &about)));
    rows.extend(tip.map(|tip| styled(dim, &format!("tip: {tip}"))));
    rows
}

/// The tip at `index`, rotating through the list.
fn tip_at(index: usize) -> &'static str {
    TIPS.get(index.checked_rem(TIPS.len()).unwrap_or_default())
        .copied()
        .unwrap_or_default()
}

/// Shows the next tip: `<state root>/tip-index` holds the next index (missing
/// or unreadable counts as 0) and is moved on by one. Errors are ignored.
fn next_tip(state_root: &Utf8Path) -> &'static str {
    let path = state_root.join("tip-index");
    let index = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| text.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let _ = rune_core::paths::create_missing_dir(state_root);
    let _ = std::fs::write(&path, index.saturating_add(1).to_string());
    tip_at(index)
}

/// What a Windows console without terminal sequences is told at the start.
#[cfg(windows)]
const CONSOLE_WITHOUT_SEQUENCES: &str = "this console does not support terminal sequences; using line mode (Windows Terminal gives the full interface)";

/// Locks a mutex, recovering the value when a holder panicked.
fn lock_value<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Builds an interactive session.
///
/// Split from the loop so the command surface can report a configuration problem
/// before a terminal is taken over.
pub fn prepare(
    settings: &Settings,
    paths: &Paths,
    workspace: &Utf8Path,
    resume: Option<SessionId>,
) -> Result<SessionConfig> {
    let endpoint = connection(settings, paths)?;
    let mut config = assemble(settings, paths, workspace, endpoint, None)?;
    config.resume = resume;
    Ok(config)
}

/// Finds the endpoint of the settings, which a session with a terminal can do
/// without a model.
///
/// It can ask for one before its first turn, which is what makes `rune` alone
/// work on a connection that was made without naming a model. The refusal still
/// happens for a caller that cannot be asked, because a turn sent with an
/// empty identifier fails at the endpoint with nothing to act on.
fn connection(settings: &Settings, paths: &Paths) -> Result<Endpoint> {
    settings.require_provider()?;
    crate::provider_setup::validate_controls(settings)?;
    crate::provider_setup::configured_endpoint(settings, paths)
}

/// Builds a session around an endpoint: a new one, or one that `moved` there.
fn assemble(
    settings: &Settings,
    paths: &Paths,
    workspace: &Utf8Path,
    endpoint: Endpoint,
    moved: Option<parts::Start>,
) -> Result<SessionConfig> {
    // A server that fails once the session runs is told of between turns.
    let late = Notices::default();
    let start = moved.unwrap_or_else(|| {
        let late = Arc::clone(&late);
        parts::Start::Fresh(Box::new(move |warning| lock_value(&late).push(warning)))
    });
    let questions = Arc::new(TerminalQuestions::default());
    let answers: Arc<dyn Answerer> = questions.clone();
    let place = Place {
        host: &crate::hosts::TERMINAL,
        paths,
        workspace,
        questions: Some(answers),
        cancellation: questions.cancellation.clone(),
    };
    Ok(SessionConfig {
        parts: parts::ready(&place, settings, endpoint, start)?,
        accessible: false,
        first_prompt: None,
        paths: paths.clone(),
        resume: None,
        workspace: workspace.to_owned(),
        questions,
        late,
        connected: true,
        problem: None,
        reload: None,
    })
}

/// Returns the names of advertised tools, in order.
fn tool_names(tools: &[ToolSpec]) -> Vec<&str> {
    tools.iter().map(|tool| tool.name.as_str()).collect()
}

/// Returns the settings an interactive session in `workspace` runs with, and the
/// tools it offers before any server is started.
pub fn advertised(
    settings: &Settings,
    paths: &Paths,
    workspace: &Utf8Path,
) -> Result<(Settings, Vec<ToolSpec>)> {
    let place = Place {
        host: &crate::hosts::TERMINAL,
        paths,
        workspace,
        questions: Some(Arc::new(TerminalQuestions::default())),
        cancellation: Cancellation::new(),
    };
    parts::advertised(&place, settings)
}

#[cfg(test)]
mod send_probe {
    use super::SessionHost;
    #[test]
    fn session_host_can_cross_a_thread() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SessionHost>();
    }
}

#[cfg(test)]
mod tests {
    use rune_policy::decision::Outcome;

    use super::*;
    use crate::session::calls::fit_live_row;
    use crate::session::completing::completion_rows;
    use crate::session::mentions::path_completion_rows;
    use crate::session::prompt_search::history_preview;
    use crate::session::test_support::test_host;
    use crate::session::viewer::full_transcript_rows;

    #[test]
    fn banner_rows_show_version_model_mode_and_workspace() {
        let row = version_row(
            "1.2.3",
            "gpt-test",
            "auto",
            Utf8Path::new("/home/me/src/app"),
            Some(Utf8Path::new("/home/me")),
            false,
        );
        assert_eq!(
            row,
            "rune 1.2.3 \u{b7} gpt-test \u{b7} auto \u{b7} ~/src/app"
        );
        let elsewhere = version_row(
            "1",
            "m",
            "ask",
            Utf8Path::new("/srv/x"),
            Some(Utf8Path::new("/home/me")),
            true,
        );
        assert_eq!(elsewhere, "rune 1 - m - ask - /srv/x");
        let rows = intro_rows("session abc".to_owned(), Some(row), Some("a tip"), "");
        assert_eq!(rows[0], "session abc");
        assert!(rows[1].starts_with("rune 1.2.3"));
        assert_eq!(rows[2], "tip: a tip");
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_workspace_under_home_keeps_its_backslashes() {
        let row = version_row(
            "1",
            "m",
            "ask",
            Utf8Path::new(r"C:\Users\me\src\app"),
            Some(Utf8Path::new(r"C:\Users\me")),
            true,
        );
        assert_eq!(row, r"rune 1 - m - ask - ~\src\app");
    }

    #[test]
    fn banner_false_keeps_only_the_session_row() {
        assert_eq!(
            intro_rows("session abc".to_owned(), None, None, ""),
            ["session abc"]
        );
    }

    #[test]
    fn tips_rotate_by_index() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
        let first = next_tip(&root);
        let second = next_tip(&root);
        assert_eq!(first, TIPS[0]);
        assert_eq!(second, TIPS[1]);
        assert_eq!(
            std::fs::read_to_string(root.join("tip-index")).expect("index"),
            "2"
        );
        std::fs::write(root.join("tip-index"), "not a number").expect("write");
        assert_eq!(next_tip(&root), TIPS[0]);
        assert_eq!(tip_at(TIPS.len()), TIPS[0]);
    }

    #[test]
    fn base64_matches_the_standard_encoding() {
        // The clipboard is decoded by the terminal, so the alphabet and padding
        // have to be exactly the standard ones.
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64_encode(input.as_bytes()), expected, "{input:?}");
        }
    }

    #[test]
    fn base64_encodes_multibyte_text_by_its_bytes() {
        // The text is UTF-8 on the wire, so an emoji is four bytes and must not
        // be encoded as one character.
        assert_eq!(base64_encode("é".as_bytes()), "w6k=");
    }

    #[test]
    fn preparing_a_session_without_a_provider_fails_before_the_terminal() {
        let settings = Settings::default();
        let paths = Paths::resolve(Some("/tmp"), None, None, None, Some("/tmp/s"));
        let outcome = prepare(&settings, &paths, Utf8Path::new("/tmp"), None);
        let Err(err) = outcome else {
            panic!("a session started with no provider configured");
        };
        assert_eq!(err.code(), ErrorCode::AuthenticationRequired);
        assert!(
            err.hint().is_some(),
            "the failure does not say how to connect a provider"
        );
    }

    #[test]
    fn an_anthropic_session_presents_its_key_the_way_anthropic_reads_it() {
        // Anthropic refuses a bearer token, so the session has to present its
        // key the way the one-shot runner does.
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = Paths::resolve(Some(root.as_str()), None, None, None, None);
        paths.ensure_roots().expect("roots");
        crate::provider_setup::connect(&paths, "anthropic", "sk-ant-test").expect("credential");

        let settings = Settings {
            provider: rune_core::config::Provider::Anthropic,
            base_url: Some("https://example.invalid".to_owned()),
            model: "claude-test".to_owned(),
            // The published list is not this test's to fetch.
            model_catalog: false,
            ..Settings::default()
        };
        let config =
            prepare(&settings, &paths, Utf8Path::new("/tmp"), None).expect("a session prepares");
        assert_eq!(
            config.parts.endpoint.auth,
            rune_net::transport::AuthStyle::ApiKeyHeader
        );
    }

    #[test]
    fn a_session_runs_with_the_rules_that_ship_with_it() {
        // A session built with an empty rule set resolves every action to the
        // mode default, so in automatic mode nothing is ever allowed and each
        // call comes back as an uncollected approval. The rules a session runs
        // with must be the ones a fresh install describes.
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = Paths::resolve(Some(root.as_str()), None, None, None, None);
        paths.ensure_roots().expect("roots");

        let provider = rune_core::config::parse_provider("chat_completions");
        crate::provider_setup::connect(&paths, provider.as_str(), "sk-test").expect("credential");

        let settings = Settings {
            provider,
            base_url: Some("https://example.invalid/v1".to_owned()),
            model: "test-model".to_owned(),
            ..Settings::default()
        };

        let config =
            prepare(&settings, &paths, Utf8Path::new("/tmp"), None).expect("a session prepares");

        assert!(
            !config.parts.rules.rules().is_empty(),
            "the session runs without any rules, so every action falls to the mode default"
        );
        assert_eq!(
            config
                .parts
                .rules
                .evaluate("glob_files", "*.md", Outcome::Ask)
                .outcome,
            Outcome::Allow,
            "a read tool would ask for approval it never gets"
        );
        // A fresh session searches freely and asks before a fetch.
        assert_eq!(
            config
                .parts
                .rules
                .evaluate("web_fetch", "https://example.com", Outcome::Allow)
                .outcome,
            Outcome::Ask,
            "a fetch ran without a question"
        );
        assert_eq!(
            config
                .parts
                .rules
                .evaluate("web_search", "release notes", Outcome::Deny)
                .outcome,
            Outcome::Allow,
            "a search was not offered by default"
        );
        // Turning the web tools off refuses both.
        let off = Settings {
            web_tools: false,
            ..settings.clone()
        };
        let off_config =
            prepare(&off, &paths, Utf8Path::new("/tmp"), None).expect("a session prepares");
        for tool in ["web_fetch", "web_search"] {
            assert_eq!(
                off_config
                    .parts
                    .rules
                    .evaluate(tool, "https://example.com", Outcome::Allow)
                    .outcome,
                Outcome::Deny,
                "{tool} was allowed with the web tools off"
            );
        }
    }

    #[test]
    fn ascii_session_covers_status_menus_streaming_and_transcript() {
        let commands = command_candidates(&[]);
        let mut host = test_host();
        let mut settings = Settings::default();
        let launch =
            crate::cli::parse(vec![std::ffi::OsString::from("--ascii")], false).expect("parse");
        crate::cli::apply_to_settings(&launch, &mut settings);
        host.ascii = settings.ascii;
        host.screen
            .width
            .store(12, std::sync::atomic::Ordering::Relaxed);
        let text = "```rust\n    abcdefghijklmnop\n```";
        host.stream.text.lock().expect("streaming").answer = text.to_owned();
        assert!(host.status_line(100).is_ascii());
        for theme in [Theme::no_color(), Theme::dark(), Theme::high_contrast()] {
            for depth in ColorDepth::ALL {
                host.theme = Mutex::new(theme.clone());
                host.depth = depth;
                assert!(host.status_line(100).is_ascii());
                let rows = completion_rows(&commands, "/", 0, &theme, depth, 8);
                assert!(rows.iter().all(|row| row.is_ascii()));
                let paths = crate::path_completion::Paths {
                    // The values are content, while the selection is a decoration.
                    range: 0..0,
                    matches: vec!["one".to_owned(), "two".to_owned()],
                };
                let rows = path_completion_rows(&paths, 0, &theme, depth, 8);
                assert!(rows.iter().all(|row| row.is_ascii()));
            }
        }
        host.theme = Mutex::new(Theme::no_color());
        let streaming = host.streaming_rows();
        let entries = [Entry::assistant(text), Entry::tool("read_file\none\ntwo")];
        let settled = render_entries(&entries, &host);
        let live: Vec<String> = render_entries(&entries[..1], &host)
            .into_iter()
            .map(|row| fit_live_row(row, 10, true))
            .collect();
        assert_eq!(streaming, live);
        assert!(streaming.iter().all(|row| row.is_ascii()));
        assert!(streaming.iter().any(|row| row.ends_with('>')));
        assert!(settled.iter().all(|row| row.is_ascii()));
        assert!(settled.iter().any(|row| row == "    abcdefghijklmnop"));
        assert!(
            full_transcript_rows(&entries, 12, host.ascii)
                .iter()
                .all(|row| row.is_ascii())
        );
        assert_eq!(
            history_preview("> first\nsecond\tline", host.ascii),
            "> first / second line"
        );
        assert_eq!(
            history_preview("> 界↵\nsecond", host.ascii),
            "> 界↵ / second"
        );
    }
}

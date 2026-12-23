//! The interactive session.
//!
//! Connects the terminal shell loop to the agent. One turn runs at a time; a
//! line typed while a turn is running is queued rather than refused, which is
//! what makes the shell usable while the model is working.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{BufRead, IsTerminal as _, Write as _};
use std::sync::{Arc, Mutex, mpsc};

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
use rune_net::cost::{Cost, Tally};
use rune_net::message::ToolSpec;
use rune_net::provider::Provider;
use rune_net::transport::Endpoint;
use rune_policy::approval::{ApprovalOutcome, Grants, SessionGrant};
use rune_policy::decision::Outcome;
use rune_policy::rules::RuleSet;
use rune_session::usage::{HelperKind, now_ms};
use rune_term::footer::{self, FooterState, ProviderRetry, StatusField, UiState};
use rune_term::input::KeyAction;
use rune_term::notify::Channel;
use rune_term::probe::{TerminalEnv, Tri};
use rune_term::shell::{Action, ExitReason, Input, InputSource, Shell};
use rune_term::theme::{ColorDepth, Slot, Theme, detect_depth};
use rune_term::transcript::{self, Display, Entry};
use rune_tools::ask_user::{Answer, Answerer, Question, Unavailable};
use rune_tools::contract::{ExecutionContext, ToolOutput};
use rune_tools::registry::Registry;

use crate::auto_review::{AutoReview, Left, OpenCall};
use crate::checkpoint::{OUTSIDE_CHANGES, RestoreAsk, error_lines, outside_change_lines};
use crate::context_watch;
use crate::parts::{self, Parts, Place};
use crate::session_log::{self, Recorder};
use calls::{Calls, HeldRow, Running, edit_hunks, hyperlinks_enabled};
use screen::{
    LiveSink, LockedSink, RowKind, Screen, flush_lines, supports_progress, sync_layout,
    terminal_height, terminal_width, write_sequence,
};
use stream::{LazyRows, ReasoningMode, Stream};
use text::{
    RESET, error_note, escape_controls, first_line_cut, format_elapsed, output_lines, plural,
    shorten, styled,
};

mod aside;
mod calls;
mod go_on;
mod hosts;
mod model_picker;
mod plan_sign_in;
mod reconnect;
mod screen;
mod setup;
mod spending;
mod stream;
#[cfg(test)]
mod test_support;
mod text;

pub(crate) use rune_tools::contract::base64_encode;
pub use setup::{can_open_unconnected, prepare_unconnected};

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

/// How many cleared drafts Up can bring back.
const CLEARED_DRAFTS: usize = 10;

/// One call waiting for the input thread's answer.
struct ApprovalRequest {
    tool: String,
    target: String,
    reason: String,
    /// Whether the answer may be remembered for the session. Never true for an
    /// action that destroys data or publishes.
    rememberable: bool,
    /// The rule an "always allow in this project" answer saves, when one may be
    /// saved: never for an action that is not rememberable.
    project_pattern: Option<String>,
    /// What the call would change, drawn under the scope, for an edit.
    preview: Vec<String>,
    /// A question shown above the request, for one the session asks itself.
    header: Option<String>,
    /// Where a command would run, for a shell request.
    cwd: Option<String>,
    answer: mpsc::SyncSender<ApprovalAnswer>,
}

/// Shows a subagent as waiting for approval until dropped.
struct AgentWaiting(Option<(Arc<crate::agent_board::Board>, u64)>);

impl AgentWaiting {
    fn begin(child: Option<(Arc<crate::agent_board::Board>, u64)>) -> Self {
        if let Some((board, seq)) = &child {
            board.set_waiting(*seq, true);
        }
        Self(child)
    }
}

impl Drop for AgentWaiting {
    fn drop(&mut self) {
        if let Some((board, seq)) = &self.0 {
            board.set_waiting(*seq, false);
        }
    }
}

/// What the user answered to an approval.
#[derive(Clone, PartialEq, Eq, Debug)]
struct ApprovalAnswer {
    /// The decision.
    outcome: ApprovalOutcome,
    /// What the user said instead, with a denial.
    message: Option<String>,
    /// Whether the user asked for a saved rule.
    always: bool,
}

impl From<ApprovalOutcome> for ApprovalAnswer {
    fn from(outcome: ApprovalOutcome) -> Self {
        Self {
            outcome,
            message: None,
            always: outcome == ApprovalOutcome::AlwaysForProject,
        }
    }
}

/// A tool worker hands questions to the thread that owns terminal input.
#[derive(Debug)]
struct QuestionRequest {
    questions: Vec<Question>,
    answer: mpsc::SyncSender<Result<Answer>>,
}

#[derive(Debug, Default)]
struct TerminalQuestions {
    requests: Mutex<Option<mpsc::Sender<QuestionRequest>>>,
    cancellation: Cancellation,
}

impl Answerer for TerminalQuestions {
    fn ask(&self, questions: &[Question], context: &ExecutionContext) -> Result<Answer> {
        let Some(requests) = self.requests.lock().ok().and_then(|slot| slot.clone()) else {
            return Unavailable.ask(questions, context);
        };
        let (answer, response) = mpsc::sync_channel(1);
        if requests
            .send(QuestionRequest {
                questions: questions.to_vec(),
                answer,
            })
            .is_err()
        {
            return Unavailable.ask(questions, context);
        }
        loop {
            self.cancellation.check()?;
            context.check_cancelled()?;
            match response.recv_timeout(rune_term::shell::POLL_INTERVAL) {
                Ok(answer) => {
                    self.cancellation.check()?;
                    context.check_cancelled()?;
                    return answer;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Unavailable.ask(questions, context);
                }
            }
        }
    }
}

/// Host state for a turn.
struct SessionHost {
    /// Whether the active objective is checked before a turn finishes.
    goal_judge: std::sync::atomic::AtomicBool,
    /// The cache routing key of every request of this session, taken from
    /// the first request's prefix.
    cache_key: Mutex<Option<String>>,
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
    /// Base instructions, rebuilt only at a checkpoint or on `/reload`.
    instructions: Mutex<String>,
    /// Leading bytes of the instructions that are the same in every workspace.
    stable_instructions_len: std::sync::atomic::AtomicUsize,
    /// The objective written into the instructions, fixed with them.
    frozen_objective: Mutex<FrozenObjective>,
    /// Changes the model has not been told about yet, in the order they happened.
    pending_updates: Mutex<Vec<PendingUpdate>>,
    /// Commands the user ran with `!` since the last prompt, oldest first.
    user_shell: Mutex<Vec<String>>,
    /// What the instructions were built from, to notice when it changes.
    watched: Mutex<context_watch::Watched>,
    /// Bytes of each instruction section, for the context breakdown.
    instruction_sizes: Mutex<rune_agent::tokens::InstructionSizes>,
    /// The instructions with the repository map, fixed until compaction.
    mapped: prompt::MappedInstructions,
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
    /// Messages to run as turns after the running one, oldest first.
    queued: Mutex<std::collections::VecDeque<Queued>>,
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
    /// The newest plan the model reported, pinned above the prompt.
    plan: Mutex<Option<rune_tools::PlanUpdate>>,
    /// Whether the pinned plan is drawn; Ctrl+T flips it.
    plan_visible: std::sync::atomic::AtomicBool,
    /// Workspace paths offered by `@` mentions and Tab completion.
    files: crate::file_index::SharedIndex,
    /// Workspace-relative paths this session read, changed or mentioned.
    touched: Mutex<std::collections::BTreeSet<String>>,
    /// Drafts cleared by Escape or Control-C, newest last, for Up to recall.
    cleared: Mutex<std::collections::VecDeque<String>>,
    /// When a first Escape over a typed draft armed the interrupt.
    escape_armed: Mutex<Option<std::time::Instant>>,
    /// Whether the idle caret touches a paste chip, which Ctrl-O expands.
    on_chip: std::sync::atomic::AtomicBool,
    /// Steering submitted and not yet taken in by the turn, oldest first.
    pending_steer: Mutex<Vec<String>>,
    events: Arc<Mutex<Vec<Event>>>,
    /// The pending or active retry, drawn only through the live footer.
    provider_retry: Mutex<Option<ProviderRetry>>,
    /// Largest observed conversation size, estimated when usage is unavailable.
    context_used: std::sync::atomic::AtomicU64,
    /// Largest answer the current model produces, or zero when unknown.
    output_limit: std::sync::atomic::AtomicU64,
    /// What the provider's models cost.
    prices: crate::spend::PriceBook,
    /// Whether the fetched catalog says the current model takes images.
    vision: std::sync::atomic::AtomicBool,
    /// Images tools returned, carried into every request.
    tool_images: crate::attachments::ToolImages,
    /// Estimated spend, in millionths of a dollar, at which requests stop.
    spend_limit: Mutex<Option<u64>>,
    /// Whether sandboxed shell commands may use the network; `/network` sets it.
    network: std::sync::atomic::AtomicBool,
    /// Set once the session has asked to allow the network after a command
    /// failed without it, so it never asks twice.
    network_asked: std::sync::atomic::AtomicBool,
    /// Present while the meter uses an estimate rather than provider usage.
    context_source: Mutex<Option<&'static str>>,
    /// Size of the context window, zero when the provider stated none.
    ///
    /// Atomic because choosing another model mid-session changes the window the
    /// status line is measured against, and the status line only has `&self`.
    context_limit: std::sync::atomic::AtomicU64,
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
    /// What the next submitted prompt is echoed as, when not its own text.
    echo_as: Mutex<Option<String>>,
    /// Saves the idle draft while it is typed, when keys are read.
    autosave: Mutex<Option<crate::draft::Autosave>>,
    /// Images attached in this session, put into every request.
    images: crate::attachments::SessionImages,
    /// The id the next attached image gets.
    next_image: std::sync::atomic::AtomicU64,
    /// Whether the model accepts images, when its catalog entry said.
    model_vision: Mutex<Option<bool>>,
    /// The image files of the prompt just submitted.
    pending_images: Mutex<Vec<std::path::PathBuf>>,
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
    /// What the main model used in this turn so far.
    main_usage: crate::helper_usage::MainUsage,
    /// What this session has spent, for `/cost`.
    totals: Mutex<Totals>,
    /// The same money as a limit counts it.
    spending: Mutex<spending::Spending>,
    /// The bytes each file held before this session first wrote to it, for
    /// `/undo`.
    ///
    /// Keyed by path and written once per file, so the entry is the state
    /// before the session's first change rather than before its latest: putting
    /// a file back to where a chain of edits began is what a single undo
    /// command can honestly do. A file the session created is held as absent,
    /// so undoing removes it.
    undo: Mutex<BTreeMap<Utf8PathBuf, Option<Vec<u8>>>>,
    /// Workspace snapshots at turn boundaries, when the workspace is a git work tree.
    checkpoints: Option<crate::checkpoint::Checkpoints>,
    /// Turn whose start snapshot a changing tool call already waited for.
    checkpoint_waited: std::sync::atomic::AtomicU64,
    /// Lines the checkpoint worker asked to show, not yet in the transcript.
    checkpoint_notices: Arc<Mutex<Vec<String>>>,
    /// Where edit pre-images are kept on disk when checkpoints are on but the
    /// workspace has no git repository.
    preimage_dir: Mutex<Option<Utf8PathBuf>>,
    /// Pre-images written to `preimage_dir` so far.
    preimage_count: std::sync::atomic::AtomicUsize,
    /// Whether the session said command changes cannot be undone here.
    command_notice_shown: std::sync::atomic::AtomicBool,
    /// Failures of hooks run on their own thread, not yet in the transcript.
    hook_notices: Arc<Mutex<Vec<String>>>,
    /// Attached only while a terminal input loop can collect an answer.
    approval_requests: Mutex<Option<mpsc::Sender<ApprovalRequest>>>,
    /// The change an edit awaiting a decision would make, for its prompt.
    approval_preview: Mutex<Vec<String>>,
    /// Where a command awaiting a decision would run, for its prompt.
    approval_cwd: Mutex<Option<String>>,
    /// The hint row's text while an approval is open.
    approval_hint: Mutex<Option<&'static str>>,
    /// Exact actions approved for the rest of this session.
    grants: Mutex<Grants>,
    /// Whether the session is planning: only reads and plan updates may run.
    planning: std::sync::atomic::AtomicBool,
    /// Whether the command being decided is one the user typed.
    typed_command: std::sync::atomic::AtomicBool,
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
    /// The last request as it was sent, which a cache warming ping repeats.
    last_plan: Mutex<Option<rune_net::provider::RequestPlan>>,
    /// Ends cache warming when the session is no longer idle.
    warming: Arc<crate::cache_warming::WarmState>,
    /// Time between cache warming pings.
    warm_interval: std::time::Duration,
    /// Model a custom command chose for the next prompt only.
    pending_model: Mutex<Option<String>>,
    /// The model that held the conversation until another was chosen, until the
    /// next request: it shortens a conversation the new one cannot hold.
    earlier: Mutex<Option<rune_agent::earlier::Earlier>>,
    /// Custom commands whose ignored directives were already reported.
    ignored_reported: Mutex<std::collections::BTreeSet<String>>,
    /// The agent profile in force; its allow list filters the advertised tools.
    agent: Mutex<Option<rune_core::agent_profile::AgentProfile>>,
    /// The profile text written into the instructions, fixed with them: a
    /// profile chosen later reaches the model as an update, and is written
    /// here at the next rebuild.
    frozen_agent: Mutex<Option<String>>,
    /// Whether there is a connection, and the card that sets one up.
    setup: setup::Setup,
}

/// Runs one turn on a model other than the session's, restoring it on drop.
///
/// A guard rather than a reset after the turn, because a turn can end through
/// an error on any of several paths and each must leave the session model.
struct TurnModel<'a> {
    host: &'a SessionHost,
    previous: String,
}

impl<'a> TurnModel<'a> {
    fn apply(host: &'a SessionHost, model: &str) -> Self {
        let previous = std::mem::replace(&mut *lock_model(&host.model), model.to_owned());
        Self { host, previous }
    }
}

impl Drop for TurnModel<'_> {
    fn drop(&mut self) {
        std::mem::take(&mut self.previous).clone_into(&mut lock_model(&self.host.model));
    }
}

/// Locks the model, recovering from a poisoned lock.
///
/// A panic elsewhere must not make the session unable to name its own model,
/// so the value is taken as it stands.
fn lock_model(model: &Mutex<String>) -> std::sync::MutexGuard<'_, String> {
    model
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Host for SessionHost {
    rune_agent::host_without!(answer_note);

    fn refused(&self, category: Option<&str>) {
        *lock_value(&self.refusal) = category.map(str::to_owned);
    }

    /// Someone is there to watch the retries and to stop them.
    fn retry_policy(&self, max_attempts: usize) -> rune_agent::retry::RetryPolicy {
        rune_agent::retry::RetryPolicy::interactive(max_attempts)
    }

    fn dialect(&self) -> &dyn Provider {
        self.dialect.as_ref()
    }

    fn endpoint(&self) -> std::borrow::Cow<'_, Endpoint> {
        std::borrow::Cow::Owned(lock_value(&self.endpoint).clone())
    }

    fn compat(
        &self,
        model: &str,
    ) -> (
        rune_net::compat::EndpointCompat,
        rune_net::compat::ModelTraits,
    ) {
        self.compat.resolve(model)
    }

    fn model(&self) -> String {
        lock_model(&self.model).clone()
    }

    fn instructions(&self) -> String {
        let base = lock_value(&self.instructions).clone();
        let mut instructions = self.mapped.get(
            &base,
            self.context.workspace(),
            &crate::ask::map_limits(&self.limits, self.permission_settings.experiments),
        );
        // Fixed with the rest of the prefix: a goal set later reaches the
        // model as an update, and is written here at the next rebuild.
        let objective = {
            let mut frozen = lock_value(&self.frozen_objective);
            if *frozen == FrozenObjective::Unread {
                *frozen = FrozenObjective::Fixed(
                    self.recorder
                        .as_ref()
                        .and_then(|recorder| lock_value(recorder).objective().map(str::to_owned)),
                );
            }
            match &*frozen {
                FrozenObjective::Fixed(objective) => objective.clone(),
                FrozenObjective::Unread => None,
            }
        };
        if let Some(block) = lock_value(&self.frozen_agent).as_deref() {
            instructions.push_str("\n\n");
            instructions.push_str(block);
        }
        if let Some(objective) = objective {
            instructions.push_str("\n\nActive session objective:\n");
            instructions.push_str(&objective);
        }
        instructions
    }

    fn stable_instructions_len(&self) -> usize {
        self.stable_instructions_len
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn instruction_sizes(&self) -> rune_agent::tokens::InstructionSizes {
        let base = lock_value(&self.instructions).clone();
        let mapped = self.mapped.get(
            &base,
            self.context.workspace(),
            &crate::ask::map_limits(&self.limits, self.permission_settings.experiments),
        );
        // The map follows the base after a blank line.
        let map = mapped.len().saturating_sub(base.len().saturating_add(2));
        rune_agent::tokens::InstructionSizes {
            map,
            ..*lock_value(&self.instruction_sizes)
        }
    }

    fn step_appendix(
        &self,
        history: &History,
        results: &[turn::CallResult],
    ) -> Option<turn::Appendix> {
        self.watch_instruction_files();
        let lines = self.take_updates();
        let rules = self.permission_settings.context.then(|| {
            context_watch::scoped_rules(history, results, self.context.workspace(), &self.limits)
        });
        let mut appendix = rules.flatten().unwrap_or_default();
        if !lines.is_empty() {
            let update = turn::context_update(&lines);
            appendix.text = if appendix.text.is_empty() {
                update
            } else {
                format!("{update}\n{}", appendix.text)
            };
        }
        (!appendix.text.is_empty()).then_some(appendix)
    }

    fn goal_judge(&self) -> Option<String> {
        if !self.goal_judge.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        self.recorder
            .as_ref()?
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .objective()
            .map(str::to_owned)
    }

    fn lowest_effort(&self) -> Effort {
        turn::lowest_accepted_effort(self)
    }

    fn objective_tokens_remaining(&self) -> Option<u64> {
        let recorder = self
            .recorder
            .as_ref()?
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        recorder
            .objective_budget()
            .map(|(budget, tokens)| budget.saturating_sub(tokens))
    }

    fn account_objective_tokens(&self, tokens: u64) -> Result<()> {
        if let Some(recorder) = &self.recorder {
            recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .account_objective_tokens(tokens)?;
        }
        Ok(())
    }

    fn tools(&self) -> Vec<ToolSpec> {
        let mut tools = self.tools.clone();
        if let Some(agent) = lock_value(&self.agent).as_ref() {
            crate::agent_profiles::filter_tools(&mut tools, agent.tools.as_deref());
        }
        tools
    }

    fn tool_activity(&self, name: &str) -> Option<rune_tools::Activity> {
        self.registry.activity(name)
    }

    fn tool_permission_target(&self, name: &str, arguments: &serde_json::Value) -> Option<String> {
        turn::permission_target_for(&self.registry, name, arguments)
    }

    #[cfg(not(target_family = "wasm"))]
    fn concurrent_tool_host(&self, name: &str) -> Option<&(dyn Host + Sync)> {
        // Children read, or change files in a copy of their own, so leading
        // `subagent` calls run together too.
        (name == "subagent" || self.registry.get(name)?.is_read_only()).then_some(self)
    }

    fn tool_attachments(&self, result: &turn::CallResult) -> Vec<rune_net::message::ContentPart> {
        self.tool_images.attach(result)
    }

    fn provider_head_timeout_ms(&self) -> Option<u64> {
        crate::provider_setup::provider_head_timeout_ms(&self.permission_settings)
    }

    fn temperature(&self) -> Option<f64> {
        self.permission_settings.temperature
    }

    fn meters_steps(&self) -> bool {
        self.permission_settings.experiments.meter
    }

    fn guards_tests(&self) -> bool {
        self.permission_settings.experiments.test_guard
    }

    fn other_providers(&self) -> Vec<String> {
        let others = self
            .usage_paths
            .as_ref()
            .map(|paths| crate::connections::elsewhere(&self.permission_settings, paths));
        others
            .into_iter()
            .flatten()
            .map(|other| other.provider)
            .collect()
    }

    fn step_cost(
        &self,
        provider: Option<&str>,
        model: &str,
        usage: &rune_net::stream::Usage,
    ) -> Option<u64> {
        let provider = provider.unwrap_or_else(|| self.provider_name());
        self.prices.cost_now(provider, model, usage)
    }

    fn conversation(&self) -> Option<String> {
        Some(rune_net::providers::conversation_named(
            &self.session_id_name(),
        ))
    }

    fn record_judge_usage(&self, usage: &rune_net::stream::Usage) {
        self.main_usage.add(*usage);
        self.log_usage(usage);
    }

    fn cache_key(&self) -> Option<String> {
        Some(
            lock_value(&self.cache_key)
                .get_or_insert_with(|| {
                    rune_net::provider::prefix_cache_key(&self.instructions(), &self.tools())
                })
                .clone(),
        )
    }

    fn accepts_images(&self) -> bool {
        if !self.dialect().capabilities().images {
            return false;
        }
        if self.vision.load(std::sync::atomic::Ordering::Relaxed) {
            return true;
        }
        let Some(paths) = &self.usage_paths else {
            return false;
        };
        let mut settings = self.permission_settings.clone();
        settings.model = self.model_name();
        crate::provider_setup::cached_vision(&settings, paths).unwrap_or(false)
    }

    fn effort(&self) -> Effort {
        let (requested, effective) = self.effective_effort();
        if requested != Effort::Auto && effective != requested {
            let model = self.model_name();
            let fresh = self
                .effort_noticed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert((model.clone(), requested.as_str()));
            if fresh {
                self.draw_notice(&format!(
                    "effort {requested} is not accepted by {model}; using {effective}"
                ));
            }
        }
        effective
    }

    fn max_output_tokens(&self) -> Option<u64> {
        Some(self.output_limit.load(std::sync::atomic::Ordering::Relaxed))
            .filter(|limit| *limit > 0)
    }

    fn context_window(&self) -> Option<u64> {
        Some(
            self.context_limit
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    fn fast_mode(&self) -> bool {
        self.fast_mode
    }

    fn compaction_model(&self) -> Option<String> {
        self.permission_settings.compaction_model.clone()
    }

    fn compaction_window(&self) -> Option<u64> {
        let model = self.compaction_model()?;
        let paths = self.usage_paths.as_ref()?;
        crate::model_limits::resolve(&self.permission_settings, paths, &model, None).context_window
    }

    fn prepare_request(
        &self,
        history: &mut History,
        plan: &mut rune_net::provider::RequestPlan,
        client: &dyn rune_net::fetch::Fetch,
    ) -> Result<()> {
        self.warming.stop();
        // The terminal shows reasoning as it streams.
        plan.show_reasoning = true;
        self.tool_images.hydrate(plan);
        self.check_spend()?;
        let estimate = request_estimate(self, plan, history.anchor())?;
        if self.context_used.load(std::sync::atomic::Ordering::Relaxed) == 0
            || self
                .context_source
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
        {
            self.record_context_estimate(estimate.input_tokens);
        }
        let served = self.usage_paths.as_ref().and_then(|paths| {
            crate::served_window::before_request(
                self,
                &self.permission_settings,
                paths,
                client,
                plan,
            )
        });
        if let Some(served) = &served {
            self.adopt_context_window(Some(served.tokens), false);
        }
        let window = served.as_ref().map_or_else(
            || {
                rune_agent::compaction::Window(
                    self.context_limit
                        .load(std::sync::atomic::Ordering::Relaxed),
                )
            },
            rune_agent::compaction::ServedWindow::to_fit,
        );
        if let Some(earlier) = lock_value(&self.earlier).take() {
            rune_agent::earlier::make_room(history, plan, self, client, window, &earlier)?;
        }
        if let Some(done) = rune_agent::compaction::auto_compact(
            history, plan, self, client, window,
        )
        .map_err(|err| match &served {
            Some(served) => served.explain(err),
            None => err,
        })? {
            self.record_context_estimate(done.after_tokens);
        }
        self.remember_plan(plan);
        self.asides.remember(plan);
        Ok(())
    }

    fn compact_now(
        &self,
        history: &mut History,
        client: &dyn rune_net::fetch::Fetch,
        reason: turn::CompactReason,
    ) -> Result<bool> {
        let turn::CompactReason::Overflow { target_tokens, .. } = reason;
        rune_agent::compaction::compact_now(history, self, client, target_tokens)
    }

    fn observed_overflow(&self, model: &str, tokens: u64) {
        if let Some(paths) = &self.usage_paths {
            crate::model_limits::record_observed(
                paths,
                &rune_core::config::provider_key(&self.permission_settings.provider),
                model,
                tokens,
            );
        }
    }

    fn before_compaction(&self, history: &History) {
        self.capture_history(history);
    }

    fn context_replaced(
        &self,
        report: &rune_agent::compaction::CompactionReport,
        by: Option<&rune_agent::earlier::Earlier>,
    ) {
        // The history prefix changed, so the cache is already lost; this is
        // where a fresh map and fresh instructions cost nothing extra.
        self.rebuild_prefix();
        self.forget_context();
        self.transcript_history_len
            .store(report.remaining_turns, std::sync::atomic::Ordering::Relaxed);
        self.charge_summary(&report.usage, by);
    }

    fn compaction_abandoned(
        &self,
        usage: &rune_net::stream::Usage,
        by: Option<&rune_agent::earlier::Earlier>,
    ) {
        self.charge_summary(usage, by);
    }

    fn host_refused(
        &self,
        host: &str,
        _arguments: &serde_json::Value,
    ) -> rune_tools::hosts::HostAnswer {
        self.ask_about_host(host)
    }

    fn late_work(&self) -> Option<&dyn turn::LateWork> {
        Some(self)
    }

    fn record_child_usage(&self, model: &str, usage: &rune_net::stream::Usage) {
        self.charge(HelperKind::Main, model, usage, 1);
        if let Some(recorder) = &self.recorder {
            let mut recorder = recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Err(error) = recorder.child_usage(usage) {
                recorder.journal_failed(error);
            }
        }
    }

    fn request_cut(&self, usage: &rune_net::stream::Usage) {
        self.main_usage.add(*usage);
        self.log_usage(usage);
    }

    /// What a child may still spend counts the turn that started it, which is
    /// priced only once it ends.
    fn check_spending(&self) -> Result<()> {
        let running = self.step_cost(None, &self.model(), &self.main_usage.pending());
        self.check_spend_with(running.unwrap_or_default())
    }

    fn observe_response(&self, outcome: &rune_net::transport::StreamOutcome) {
        self.main_usage.add(outcome.usage);
        if let Some(recorder) = &self.recorder {
            let mut recorder = recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Err(error) = recorder.response(outcome) {
                recorder.journal_failed(error);
            }
        }
    }

    fn step_results(&self, results: &[turn::CallResult]) {
        if let Some(recorder) = &self.recorder {
            let mut recorder = recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Err(error) = recorder.step_results(results) {
                recorder.journal_failed(error);
            }
        }
    }

    fn journal(&self, entry: &turn::JournalEntry) {
        if let Some(recorder) = &self.recorder {
            let mut recorder = recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Err(error) = recorder.journal(entry) {
                recorder.journal_failed(error);
            }
        }
    }

    fn emit(&self, event: Event) {
        // Text is accumulated as it arrives and drawn straight away, which is
        // what makes an answer appear while it is being written rather than
        // after the whole response has been received.
        //
        // Each delta is sanitized on its own before it is kept. Model output can
        // carry sequences a terminal acts on, such as a clipboard write or a
        // screen clear, and the rows drawn from this text reach the terminal
        // as they are. A sequence split across two deltas loses its introducer
        // in the first, so what arrives in the second is plain text.
        if !self.keeps_hold(&event) {
            self.flush_held();
        }
        match &event {
            Event::ProviderRetry {
                next_attempt,
                max_attempts,
                delay,
                retry_at,
                kind,
                ..
            } => {
                let mut slot = self
                    .provider_retry
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // The offline time counts from the first unreachable retry.
                let unreachable_since = (*kind == "unreachable").then(|| {
                    slot.and_then(|retry| retry.unreachable_since)
                        .unwrap_or_else(std::time::Instant::now)
                });
                *slot = Some(ProviderRetry {
                    attempt: *next_attempt,
                    max_attempts: *max_attempts,
                    delay: Some(*delay),
                    retry_at: Some(*retry_at),
                    kind,
                    unreachable_since,
                });
                drop(slot);
                self.request_frame();
            }
            Event::ProviderRetryFinished { .. }
            | Event::TurnStarted { .. }
            | Event::Finished { .. } => {
                if matches!(event, Event::TurnStarted { .. })
                    && let Ok(mut started) = self.turn_started.lock()
                {
                    if started.is_none() {
                        self.set_progress(3);
                        self.set_title_state("working");
                    }
                    started.get_or_insert_with(std::time::Instant::now);
                }
                if self.clear_provider_retry() {
                    self.request_frame();
                }
            }
            Event::TextDelta { delta } => {
                let delta = transcript::sanitize(delta);
                if !self.journal_text(Some(&delta)) {
                    return;
                }
                // The answer has begun, so collapsed reasoning becomes its one row.
                if let Some(summary) = self.settle_reasoning() {
                    self.commit(&[summary]);
                }
                let mut reasoning = String::new();
                let rows = match self.stream.text.lock() {
                    Ok(mut streaming) => {
                        streaming.answer.push_str(&delta);
                        let rows = self.sealed_answer_rows(&mut streaming);
                        // Reasoning shown in full is above the answer, so it
                        // reaches scrollback first.
                        if !rows.is_empty()
                            && *lock_value(&self.stream.reasoning_mode) == ReasoningMode::Full
                        {
                            reasoning = std::mem::take(&mut streaming.reasoning);
                            streaming.reasoning_rows = LazyRows::default();
                        }
                        rows
                    }
                    Err(_) => Vec::new(),
                };
                if rows.is_empty() {
                    self.request_frame();
                } else {
                    let mut lines = Vec::new();
                    if !reasoning.trim().is_empty() {
                        lines = self.entry_rows(&[Entry::reasoning(reasoning)]);
                    }
                    lines.extend(self.spaced(RowKind::Assistant, &rows));
                    self.commit_lines(&lines);
                }
            }
            Event::ReasoningDelta { delta } => {
                lock_value(&self.stream.reasoning_started)
                    .get_or_insert_with(std::time::Instant::now);
                if let Ok(mut streaming) = self.stream.text.lock() {
                    streaming.reasoning.push_str(&transcript::sanitize(delta));
                }
                self.request_frame();
            }
            Event::StepRestarted { .. } => {
                if !self.journal_text(None) {
                    return;
                }
                let committed = self
                    .stream
                    .text
                    .lock()
                    .is_ok_and(|streaming| streaming.committed > 0);
                self.clear_streaming();
                if let Some(retry) = self
                    .provider_retry
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_mut()
                {
                    retry.delay = None;
                }
                if committed {
                    // What reached scrollback stays there: it was shown and is
                    // true of the attempt that failed.
                    self.commit(&[Entry::notice(
                        "the response restarted; the text above is from the failed attempt",
                    )]);
                } else {
                    self.request_frame();
                }
            }
            Event::ToolStarted { call, activity } => {
                // What the model said before calling a tool is finished, so it
                // moves into scrollback ahead of the call it led to.
                let lines = self.narration_rows();
                lock_value(&self.calls.live_tail).clear();
                if let Ok(mut running) = self.calls.running.lock() {
                    running.push(Running {
                        id: call.id.clone(),
                        label: self.running_label(call, *activity),
                        started: std::time::Instant::now(),
                        tail: call.name == "shell",
                    });
                }
                if lines.is_empty() {
                    self.draw_stream();
                } else {
                    self.commit_lines(&lines);
                }
            }
            Event::ToolFinished {
                call,
                output,
                elapsed,
            } => {
                self.touch_tool_paths(call);
                if let Ok(mut running) = self.calls.running.lock() {
                    running.retain(|running| running.id != call.id);
                }
                // A plan change is reported by its own event.
                if call.name == "update_plan" && !output.is_error {
                    self.request_frame();
                } else if let Some(activity) = self.held_activity(call, output) {
                    lock_value(&self.calls.held).push(HeldRow {
                        activity,
                        row: self.finished_row(call, output, *elapsed),
                        elapsed: *elapsed,
                    });
                    // Drawn at once, as a committed row would be.
                    self.draw_stream();
                } else {
                    self.commit_finished(call, output, *elapsed);
                }
            }
            Event::ToolDenied { call, reason } => {
                let mut lines = self.narration_rows();
                lines.extend(
                    self.entry_rows(&[Entry::notice(format!("refused {}: {reason}", call.name))]),
                );
                self.commit_lines(&lines);
            }
            Event::PlanUpdated { update } => {
                *lock_value(&self.plan) = Some(update.clone());
                if self.accessible {
                    self.draw_notice(&accessible_plan(update));
                } else {
                    let sgr = |slot| self.theme().sgr(slot, self.depth);
                    let rows = plan_rows(
                        update,
                        usize::from(self.width()),
                        &sgr(Slot::Dim),
                        &sgr(Slot::Accent),
                        self.ascii,
                    );
                    self.commit_as(RowKind::Tool, &rows);
                }
            }
            Event::Notice { text } => self.draw_notice(text),
            Event::ContextPruned {
                results,
                tokens_freed,
            } => self.draw_notice(&format!(
                "replaced {results} old tool results with receipts, about {} tokens freed",
                footer::format_tokens(*tokens_freed)
            )),
            Event::ContextCompacted {
                removed_turns,
                remaining_turns,
                settled,
                ..
            } => self.draw_notice(&format!(
                "compacted {removed_turns} earlier turn(s); {remaining_turns} turn(s) remain{}",
                if *settled { " at a settled point" } else { "" }
            )),
            // A queued message is reported once the turn ends, from the events.
            // The drain takes every pending message, oldest first.
            // Each correction is written where it entered the conversation,
            // so a resumed session sees it before the steps that followed it.
            Event::SteeringApplied { count, .. } => {
                let mut pending = lock_value(&self.pending_steer);
                let taken = (*count).min(pending.len());
                let applied: Vec<String> = pending.drain(..taken).collect();
                drop(pending);
                for text in &applied {
                    self.review.add_message(text);
                }
                if let Some(recorder) = &self.recorder {
                    let mut recorder = recorder
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    for text in &applied {
                        if let Err(error) = recorder.correction(text) {
                            recorder.journal_failed(error);
                        }
                    }
                }
            }
            // The result ends with a note saying what ran.
            Event::CallRepaired { .. } | Event::ToolRewritten { .. } => {}
            // Said in scrollback, so the reader knows why the turn went on.
            Event::VerificationRequested => {
                let mut lines = self.narration_rows();
                lines.extend(self.entry_rows(&[Entry::notice(
                    "files changed with no check since; asked for one before finishing",
                )]));
                self.commit_lines(&lines);
            }
        }
        if let Ok(mut events) = self.events.lock() {
            events.push(event);
        }
    }

    fn pre_tool_outcome(&self, call: &turn::PreparedCall) -> Result<turn::PreToolOutcome> {
        self.with_tool_hooks(|hooks| hooks.pre_tool(call))
    }

    fn turn_end(&self, text: &str, continues: u32) -> Option<(String, String)> {
        self.with_event_hooks(&self.cancellation, |hooks| hooks.turn_end(text, continues))
    }

    fn pre_compact(&self, automatic: bool) {
        self.with_event_hooks(&self.cancellation, |hooks| {
            hooks.observe(
                rune_core::config::HookEvent::PreCompact,
                &crate::hooks::payload("automatic", automatic),
            );
        });
    }

    fn post_tool_effect(&self, result: &turn::CallResult) -> Option<turn::PostToolEffect> {
        self.with_tool_hooks(|hooks| hooks.post_tool(result))
    }

    fn execute(&self, name: &str, arguments: &serde_json::Value) -> Result<ToolOutput> {
        // The session's network choice is read per call, so `/network` and an
        // answer to the network question reach the next command.
        let context = self
            .context()
            .with_accepts_images(name.starts_with("mcp_") && self.accepts_images());
        if let Some(client) = &self.mcp
            && client.tools().iter().any(|tool| tool.name == name)
        {
            return crate::mcp::call_tool(client, name, arguments, &self.cancellation, &context);
        }
        if name == "subagent"
            && let Some(subagent) = &self.subagent
        {
            return subagent.call(self, self, &self.registry, arguments, &context);
        }
        self.wait_for_checkpoint(name);
        if name == "shell" {
            self.note_command_without_repository();
            self.note_unsandboxed();
        }
        // Captured before the call so the bytes that were there can be put
        // back. A capture failure is not fatal: the call still runs, and `/undo`
        // reports that it had nothing to restore for this file.
        if let Some(path) = mutating_path(name, arguments) {
            self.remember(path);
        }
        if name == "apply_patch"
            && let Some(input) = arguments.get("input").and_then(serde_json::Value::as_str)
        {
            for path in rune_tools::apply_patch::paths(input) {
                self.remember(Utf8Path::new(&path));
            }
        }
        if name == "rename_file"
            && let (Some(source), Some(destination)) = (
                arguments.get("path").and_then(serde_json::Value::as_str),
                arguments
                    .get("new_path")
                    .and_then(serde_json::Value::as_str),
            )
        {
            // Keep the source preimage, but record only successful renames so
            // a refused directory or destination cannot pollute `/undo`.
            let source = rune_tools::resolve(&context, source)?.path;
            let destination = rune_tools::resolve(&context, destination)?.path;
            let before = match rename_snapshot(&source) {
                Ok(bytes) => Some(bytes),
                Err(error) => return Ok(ToolOutput::from_error(&error)),
            };
            let output = self.registry.call(name, arguments, &context)?;
            if !output.is_error {
                let mut undo = self
                    .undo
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                undo.entry(source).or_insert(before);
                undo.entry(destination).or_insert(None);
            }
            return Ok(output);
        }
        let context = self
            .review
            .confine(name, arguments, &context)
            .unwrap_or(context);
        let output = rune_tools::hosts::run_asking(
            &context,
            arguments,
            |context| self.registry.call(name, arguments, context),
            |host| self.ask_about_host(host),
        )?;
        if name == "shell" && self.allow_network_after(&output) {
            // The first output is discarded: the rerun is the call's result.
            let context = self.context();
            let context = self
                .review
                .confine(name, arguments, &context)
                .unwrap_or(context);
            return self.registry.call(name, arguments, &context);
        }
        Ok(output)
    }

    fn execute_with_context(
        &self,
        name: &str,
        arguments: &serde_json::Value,
        context: &ExecutionContext,
    ) -> Result<ToolOutput> {
        if context.outside_sandbox {
            self.note_command_without_repository();
        }
        if context.outside_sandbox || matches!(name, "web_fetch" | "update_plan" | "read_file") {
            self.wait_for_checkpoint(name);
            return self.registry.call(name, arguments, context);
        }
        self.execute(name, arguments)
    }

    fn decide_private_network(&self, target: Option<&str>) -> (Outcome, String) {
        let (outcome, reason) = turn::private_network_by_rules(&lock_rules(&self.rules), target);
        if outcome != Outcome::Ask {
            return (outcome, reason);
        }
        let target = target.unwrap_or("web_fetch_private");
        self.request_approval("web_fetch_private", target, reason)
    }

    fn decide_outside_sandbox(
        &self,
        command: Option<&str>,
        arguments: &serde_json::Value,
    ) -> (Outcome, String) {
        let _one = self.subagent.as_ref().map(|bridge| bridge.one_decision());
        *lock_value(&self.approval_cwd) = Some(
            arguments
                .get("cwd")
                .and_then(serde_json::Value::as_str)
                .map_or_else(|| self.shown_workspace(), str::to_owned),
        );
        let decision = self.request_approval_with(
            rune_tools::shell::OUTSIDE_SANDBOX,
            command.unwrap_or_default(),
            "it can then change and delete any file of yours; this covers this one command"
                .to_owned(),
            Some("run this command outside the sandbox?"),
        );
        lock_value(&self.approval_cwd).take();
        decision
    }

    fn decide_quietly(&self, name: &str, target: Option<&str>) -> Outcome {
        if self.refused_by_plan(name) {
            return Outcome::Deny;
        }
        crate::mcp::decide_call(
            &lock_rules(&self.rules),
            self.mode(),
            name,
            target,
            self.context.workspace(),
        )
        .0
    }

    fn decide(&self, name: &str, target: Option<&str>) -> (Outcome, String) {
        self.settle(name, target, &serde_json::Value::Null)
    }

    fn decide_with_arguments(
        &self,
        name: &str,
        target: Option<&str>,
        arguments: &serde_json::Value,
    ) -> (Outcome, String) {
        let _one = self.subagent.as_ref().map(|bridge| bridge.one_decision());
        let workspace = rune_agent::acting::workspace(self.context.workspace());
        let preview = approval_preview(
            name,
            arguments,
            &workspace,
            usize::from(self.width()),
            self.ascii,
        );
        if let Ok(mut slot) = self.approval_preview.lock() {
            *slot = preview;
        }
        *lock_value(&self.approval_cwd) = (name == "shell").then(|| {
            arguments
                .get("cwd")
                .and_then(serde_json::Value::as_str)
                .map_or_else(|| self.shown_workspace(), str::to_owned)
        });
        let decision = self.settle(name, target, arguments);
        if let Ok(mut slot) = self.approval_preview.lock() {
            slot.clear();
        }
        lock_value(&self.approval_cwd).take();
        decision
    }

    fn context(&self) -> ExecutionContext {
        // Sharing the cancellation flag is what lets a cancel reach every tool
        // in the turn rather than only the one running when it arrived.
        self.turn_context()
            .with_network(self.network.load(std::sync::atomic::Ordering::Relaxed))
    }

    fn limits(&self) -> BudgetSet {
        self.limits.clone()
    }

    fn cancellation(&self) -> Cancellation {
        self.cancellation.clone()
    }

    fn steering(&self) -> &SteeringQueue {
        &self.steering
    }

    fn provider_order(&self) -> Vec<String> {
        self.provider_order.clone()
    }

    fn provider_strict(&self) -> bool {
        self.provider_strict
    }
}

/// How a user who is asked too often about reviewed actions decides them all.
const ASK_MODE_HINT: &str = "`/permissions ask` asks you about each one instead";

impl crate::auto_review::Keeper for SessionHost {
    fn keep(&self, files: &[String], command: &str) -> std::result::Result<(), String> {
        let checkpoints = self
            .checkpoints
            .as_ref()
            .ok_or("this session has no checkpoints")?;
        let held = checkpoints.hold(checkpoints.turn(), files, command, false, HOLD_WAIT)?;
        self.show_checkpoint_notices();
        if let crate::checkpoint::Held::Now(commit) = held {
            self.checkpoint_notice(crate::checkpoint::taken_notice(
                &commit,
                command,
                &self.session_id_name(),
            ));
        }
        Ok(())
    }
}

impl turn::LateWork for SessionHost {
    fn ready(&self) -> bool {
        self.subagent
            .as_ref()
            .is_some_and(|bridge| bridge.has_arrivals())
    }

    fn take(&self) -> Vec<turn::Arrival> {
        self.subagent.as_ref().map_or_else(Vec::new, |bridge| {
            bridge.arrivals(self, self, &self.registry)
        })
    }

    fn wait(&self) -> bool {
        self.subagent
            .as_ref()
            .is_some_and(|bridge| bridge.wait_for_arrival(self))
    }
}

impl crate::subagent::Home for SessionHost {
    fn run_in_copy(
        &self,
        tools: &Registry,
        name: &str,
        arguments: &serde_json::Value,
        context: &ExecutionContext,
    ) -> Result<ToolOutput> {
        if name == "shell" {
            self.note_unsandboxed();
        }
        let call = |context: &ExecutionContext| {
            let confined = self.review.confine(name, arguments, context);
            tools.call(name, arguments, confined.as_ref().unwrap_or(context))
        };
        let output = call(context)?;
        if name == "shell" && self.allow_network_after(&output) {
            return call(&context.fork().with_network(true));
        }
        Ok(output)
    }

    fn child_returned(&self, _host: &dyn Host, name: &str, output: &ToolOutput) {
        // What the model said before it waited comes first.
        let said = self.narration_rows();
        if !said.is_empty() {
            self.commit_lines(&said);
        }
        let call = turn::PreparedCall {
            id: name.to_owned(),
            name: "subagent".to_owned(),
            arguments: "{}".to_owned(),
        };
        self.commit_finished(&call, output, std::time::Duration::ZERO);
    }

    fn before_changes(&self, by: &str, existing: &[String], files: &[String]) {
        use crate::auto_review::Keeper as _;
        self.wait_for_checkpoint("subagent");
        if self.checkpoints.is_some()
            && !existing.is_empty()
            && let Err(why) = self.keep(existing, &format!("the changes of {by}"))
        {
            self.checkpoint_notice(format!("undo may not take back all {by} changed: {why}"));
        }
        for file in files {
            self.remember(Utf8Path::new(file));
            self.touch(file);
        }
    }
}

impl SessionHost {
    /// Runs one turn with the children it starts.
    fn run_turn(&self, history: &mut History) -> Result<turn::TurnOutcome> {
        crate::subagent::run_turn(
            history,
            self,
            self,
            &self.registry,
            self.subagent.as_deref(),
        )
    }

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

    /// Whether plan mode refuses a tool, whatever the rules say of it.
    fn refused_by_plan(&self, name: &str) -> bool {
        self.planning.load(std::sync::atomic::Ordering::Relaxed)
            && name != "update_plan"
            && !self
                .registry
                .get(name)
                .is_some_and(rune_tools::Tool::is_read_only)
    }

    /// Where the call being decided works, as an approval shows it.
    fn shown_workspace(&self) -> String {
        rune_agent::acting::workspace(Utf8Path::new(&self.workspace)).into_string()
    }

    /// Says once that commands run without a sandbox on Windows.
    fn note_unsandboxed(&self) {
        if let Some(paths) = &self.usage_paths
            && let Some(notice) =
                crate::sandbox::windows_notice(&self.permission_settings, &paths.state_root)
        {
            self.checkpoint_notice(notice.to_owned());
        }
    }

    /// Settles a call by plan mode, the rules, the review of `auto` mode and the
    /// user, in that order.
    fn settle(
        &self,
        name: &str,
        target: Option<&str>,
        arguments: &serde_json::Value,
    ) -> (Outcome, String) {
        // Plan mode is enforced here, before any rule or mode, so no rule, mode
        // or approval can let a change through while the session is planning.
        if self.refused_by_plan(name) {
            let decision = rune_policy::decision::Decision::matched(
                Outcome::Deny,
                rune_policy::decision::Layer::Session,
                "plan mode",
            );
            return (decision.outcome, decision.explain());
        }
        let mode = self.mode();
        let (outcome, reason) = crate::mcp::decide_call(
            &lock_rules(&self.rules),
            mode,
            name,
            target,
            self.context.workspace(),
        );
        if outcome != Outcome::Ask {
            return (outcome, reason);
        }

        if mode != PermissionMode::Auto {
            return self.request_approval(name, target.unwrap_or(name), reason);
        }

        // In automatic mode an unresolved action gets one narrow review before
        // it costs a person's attention. A clear runs it; anything else is put
        // to the user, who can see more than a reviewer can.
        let rules = lock_rules(&self.rules).clone();
        // As the call would run, with the network the session has by now.
        let copy = rune_agent::acting::context();
        let in_copy = copy.is_some();
        let context = copy.unwrap_or_else(|| self.context());
        let call = OpenCall {
            tool: name,
            target,
            arguments,
            rules: &rules,
            registry: &self.registry,
            context: &context,
            paths: self.usage_paths.as_ref(),
            // A command typed between turns belongs to none that undo could
            // take back without the rest of it.
            keeper: if self
                .typed_command
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                Err("undo covers what the agent does, not a command you type")
            } else if in_copy && self.checkpoints.is_some() {
                Ok(&crate::subagent::InCopy)
            } else {
                Ok(self)
            },
        };
        let action = call.label();
        // An answer the user already gave for the session is not reviewed.
        let granted = self
            .grants
            .lock()
            .is_ok_and(|grants| grants.allows(name, action));
        if granted {
            return self.request_approval(name, action, reason);
        }
        let tell = |text: &str| self.commit_notice(text);
        match self
            .review
            .settle_with_user(&call, reason, ASK_MODE_HINT, &tell)
        {
            Left::Run(why) => (Outcome::Allow, why),
            Left::Ask { why, held } => match self.request_approval(name, action, why.clone()) {
                // Nobody is there to ask, so the hold stands.
                (Outcome::Ask, _) if held => (Outcome::Deny, why),
                answered => answered,
            },
        }
    }

    /// The row under a turn's summary that says what its result rests on.
    fn proof_row(&self, proof: &str, verdict: turn::Verification) -> String {
        const INDENT: usize = 2;
        let theme = self.theme();
        let slot = match verdict {
            turn::Verification::Failed => Slot::Error,
            turn::Verification::Partial | turn::Verification::Unverified => Slot::Warning,
            _ => Slot::Dim,
        };
        let text = transcript::sanitize(proof);
        let width = usize::from(self.width()).saturating_sub(INDENT);
        let (shown, _) = rune_term::width::truncate_to_width(&text, width);
        format!(
            "{}  {shown}{}",
            theme.sgr(slot, self.depth),
            rune_term::engine::Style::RESET
        )
    }

    /// A context for one tool call of the current turn.
    fn turn_context(&self) -> ExecutionContext {
        lock_value(&self.turn_context).fork()
    }

    /// Gives the next turn's tools a flag of their own, so an interrupt of
    /// the last turn does not cancel them.
    fn fresh_turn_context(&self) {
        *lock_value(&self.turn_context) = self.context.with_fresh_cancellation();
    }

    /// Cancels the tools of the current turn.
    fn turn_context_cancel(&self) {
        lock_value(&self.turn_context).cancellation().cancel();
    }

    /// Stops the current turn and the tool it is running.
    fn interrupt(&self) {
        self.cancellation.cancel();
        self.turn_context_cancel();
    }

    /// Keeps a draft the user cleared, so Up can bring it back.
    fn save_cleared(&self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        let mut cleared = lock_value(&self.cleared);
        cleared.push_back(text.to_owned());
        while cleared.len() > CLEARED_DRAFTS {
            cleared.pop_front();
        }
    }

    /// The prompts Up walks: the recorded ones, then the cleared drafts.
    fn recall_list(&self, prompts: &[String]) -> Vec<String> {
        let mut list = prompts.to_vec();
        for text in lock_value(&self.cleared).iter() {
            if list.last() != Some(text) {
                list.push(text.clone());
            }
        }
        list
    }

    /// Shows the second-Escape hint for as long as the gesture waits.
    fn arm_escape_hint(&self, armed: bool) {
        *lock_value(&self.escape_armed) = armed.then(std::time::Instant::now);
    }

    /// The hint row's text while a first Escape waits for its second.
    fn escape_hint(&self) -> Option<&'static str> {
        lock_value(&self.escape_armed)
            .is_some_and(|armed| armed.elapsed() <= rune_term::shell::ESCAPE_CANCEL_WINDOW)
            .then_some("esc again to interrupt")
    }

    /// Whether the prompt cache is kept warm while idle: the setting is on,
    /// the dialect is Anthropic and the session is online.
    fn warming_allowed(&self) -> bool {
        self.permission_settings.cache_warming
            && self.dialect.name() == rune_net::anthropic::NAME
            && !lock_value(&self.endpoint).offline
    }

    /// Keeps the request about to be sent, for a cache warming ping to repeat.
    fn remember_plan(&self, plan: &rune_net::provider::RequestPlan) {
        if self.warming_allowed() {
            *self
                .last_plan
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(plan.clone());
        }
    }

    /// Starts keeping the prompt cache warm after a completed turn.
    fn start_warming(&self) -> Option<std::thread::JoinHandle<u32>> {
        if !self.warming_allowed() {
            return None;
        }
        let plan = self
            .last_plan
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()?;
        Some(crate::cache_warming::start(
            &self.warming,
            crate::cache_warming::Warmer {
                plan,
                endpoint: lock_value(&self.endpoint).clone(),
                dialect: Box::new(rune_net::anthropic::Anthropic),
                timeouts: rune_net::transport::RequestTimeouts::from_settings(
                    &self.limits,
                    self.provider_head_timeout_ms(),
                ),
                usage: self.helper_usage.clone(),
                interval: self.warm_interval,
            },
        ))
    }

    /// Ends cache warming; the session is no longer idle on the same prefix.
    fn stop_warming(&self) {
        self.warming.stop();
    }

    /// Queues a line telling the model about a change.
    fn queue_update(&self, line: String) {
        queue(&self.pending_updates, PendingUpdate::other(line));
    }

    /// Takes the commands the user ran since the last prompt as one block to
    /// put before it, or `None` when there were none.
    fn take_user_shell(&self) -> Option<String> {
        let blocks = std::mem::take(&mut *lock_value(&self.user_shell));
        (!blocks.is_empty()).then(|| {
            rune_core::secrets::mask_message(self.context.workspace(), &blocks.join("\n\n"))
        })
    }

    /// Runs a command the user typed through the same policy and tool as the
    /// model's commands, and, with `carry`, keeps what it printed for the next
    /// prompt.
    fn run_user_shell(&self, command: &str, carry: bool) {
        let arguments = serde_json::json!({ "action": "run", "command": command });
        // The user typed this command, so that is what a reviewer is told.
        self.review
            .begin_turn(&format!("Run this command: {command}"));
        let call = turn::PreparedCall {
            id: String::from("user-shell"),
            name: String::from("shell"),
            arguments: arguments.to_string(),
        };
        self.typed_command
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let (outcome, reason) = self.decide_with_arguments("shell", Some(command), &arguments);
        self.typed_command
            .store(false, std::sync::atomic::Ordering::Relaxed);
        match outcome {
            Outcome::Allow => {}
            Outcome::Deny => {
                self.emit(Event::ToolDenied { call, reason });
                return;
            }
            Outcome::Ask => {
                self.emit(Event::ToolDenied {
                    call,
                    reason: format!("{reason}; nothing in this session could approve it"),
                });
                return;
            }
        }
        self.emit(Event::ToolStarted {
            call: call.clone(),
            activity: rune_tools::Activity::Execute,
        });
        let started = std::time::Instant::now();
        let (output, ran) = match self.execute("shell", &arguments) {
            Ok(output) => (output, true),
            Err(err) if err.code() == ErrorCode::Cancelled => {
                (ToolOutput::failure("interrupted"), false)
            }
            Err(err) => (ToolOutput::from_error(&err), false),
        };
        self.emit(Event::ToolFinished {
            call,
            output: output.clone(),
            elapsed: started.elapsed(),
        });
        if ran && carry {
            lock_value(&self.user_shell).push(user_shell_block(command, &output));
        }
    }

    /// Takes every queued line, oldest first.
    fn take_updates(&self) -> Vec<String> {
        std::mem::take(&mut *lock_value(&self.pending_updates))
            .into_iter()
            .map(|update| update.line)
            .collect()
    }

    /// Queues a line for each instruction file that changed on disk.
    fn watch_instruction_files(&self) {
        let workspace = self.context.workspace().to_owned();
        for (path, line) in lock_value(&self.watched).file_changes(&workspace) {
            queue(&self.pending_updates, PendingUpdate::file(path, line));
        }
    }

    /// Queues lines for everything a new prompt should hear about.
    fn watch_before_prompt(&self) {
        self.watch_instruction_files();
        let Some(paths) = &self.usage_paths else {
            return;
        };
        let workspace = self.context.workspace().to_owned();
        let mut watched = lock_value(&self.watched);
        for line in watched.skill_changes(&workspace, &paths.config_root) {
            queue(&self.pending_updates, PendingUpdate::skill(line));
        }
        if let Some(line) = watched.test_command_change(&workspace) {
            queue(&self.pending_updates, PendingUpdate::other(line));
        }
    }

    /// The overlay id of the current model's family.
    fn overlay_id(&self) -> &'static str {
        self.compat.resolve(&self.model_name()).1.prompt_overlay
    }

    /// Re-derives the instructions, the map and the objective from what is
    /// on disk now, and drops queued news they already carry.
    fn rebuild_prefix(&self) {
        self.mapped.refresh();
        *lock_value(&self.frozen_objective) = FrozenObjective::Unread;
        *lock_value(&self.frozen_agent) = lock_value(&self.agent)
            .as_ref()
            .and_then(crate::agent_profiles::instructions_block);
        let Some(paths) = &self.usage_paths else {
            return;
        };
        let workspace = self.context.workspace().to_owned();
        let refusals = crate::permissions::refusals(&self.permission_settings);
        let base = prompt::base_prompt_with(
            &workspace,
            &paths.config_root,
            &self.limits,
            &prompt::PromptOptions {
                variant: self.permission_settings.experiments.prompt,
                tools: &tool_names(&self.tools),
                overlay: Some(self.overlay_id()),
                overlay_switch: self.permission_settings.experiments.overlay,
                without_instruction_files: !self.permission_settings.context,
                refusals: refusals.as_deref(),
            },
        );
        *lock_value(&self.instruction_sizes) = crate::ask::instruction_sizes(&base);
        *lock_value(&self.instructions) = base.instructions;
        self.stable_instructions_len
            .store(base.stable_len, std::sync::atomic::Ordering::Relaxed);
        *lock_value(&self.watched) = context_watch::Watched::of(
            &workspace,
            &paths.config_root,
            self.permission_settings.context,
        );
        lock_value(&self.pending_updates)
            .retain(|update| matches!(update.kind, UpdateKind::Other | UpdateKind::Files));
        self.save_prefix();
    }

    /// Leaves what the conversation that ends was still to be told, and its plan.
    /// A `branch` of it still hears of files that were put back.
    fn leave_conversation(&self, branch: bool) {
        lock_value(&self.pending_updates)
            .retain(|update| branch && update.kind == UpdateKind::Files);
        *lock_value(&self.plan) = None;
    }

    /// Opens with the bytes the saved session `id` opened with, so that the
    /// provider's cached prefix still applies and what changed on disk since is
    /// told in the next message; with new ones when those no longer fit.
    fn reopen_prefix(&self, paths: &Paths, id: &SessionId) {
        let saved = crate::session_prefix::load(paths, id).filter(|saved| {
            saved.fits(self.provider_name(), &self.model(), |_| true) && saved.tools == self.tools
        });
        let Some(saved) = saved else {
            self.rebuild_prefix();
            return;
        };
        *lock_value(&self.cache_key) = None;
        *lock_value(&self.frozen_objective) = FrozenObjective::Unread;
        *lock_value(&self.frozen_agent) = lock_value(&self.agent)
            .as_ref()
            .and_then(crate::agent_profiles::instructions_block);
        self.mapped
            .go_back(format!("{}{}", saved.instructions, saved.map));
        *lock_value(&self.watched) = context_watch::Watched::seeded(
            &saved.instruction_files,
            saved.skills,
            saved.test_command,
        );
        self.stable_instructions_len
            .store(saved.stable_len, std::sync::atomic::Ordering::Relaxed);
        *lock_value(&self.instructions) = saved.instructions;
    }

    /// Saves the prefix this session's requests open with, so a resume with
    /// the same model sends the same bytes. A failure only costs the cache.
    fn save_prefix(&self) {
        let (Some(paths), Some(recorder)) = (&self.usage_paths, &self.recorder) else {
            return;
        };
        let id = lock_value(recorder).id();
        let base = lock_value(&self.instructions).clone();
        let mapped = self.mapped.get(
            &base,
            self.context.workspace(),
            &crate::ask::map_limits(&self.limits, self.permission_settings.experiments),
        );
        let map = mapped.get(base.len()..).unwrap_or_default().to_owned();
        let prefix = {
            let watched = lock_value(&self.watched);
            crate::session_prefix::SavedPrefix::new(
                self.permission_settings.provider.as_str(),
                &self.model(),
                base,
                self.stable_instructions_len
                    .load(std::sync::atomic::Ordering::Relaxed),
                map,
                self.tools.clone(),
                watched.file_records(),
                watched.skill_names(),
                watched.test_command(),
            )
        };
        if let Err(err) = crate::session_prefix::save(paths, &id, &prefix) {
            self.draw_notice(&format!("the session prefix was not saved: {err}"));
        }
    }

    /// Shows this session as waiting for the user until the guard is dropped.
    fn asking(&self, question: &str) -> Option<rune_session::live::Waiting> {
        let activity = lock_value(self.recorder.as_ref()?).activity();
        Some(activity.waiting(question, &self.secrets()))
    }

    /// Waits for a terminal answer while allowing cancellation to wake us.
    fn request_approval(&self, tool: &str, target: &str, reason: String) -> (Outcome, String) {
        self.request_approval_with(tool, target, reason, None)
    }

    /// [`Self::request_approval`] with a question shown above the request.
    fn request_approval_with(
        &self,
        tool: &str,
        target: &str,
        reason: String,
        header: Option<&str>,
    ) -> (Outcome, String) {
        if self
            .grants
            .lock()
            .is_ok_and(|grants| grants.allows(tool, target))
        {
            return (
                Outcome::Allow,
                format!("{reason}; approved earlier in this session"),
            );
        }
        let Some(requests) = self
            .approval_requests
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
        else {
            return (Outcome::Ask, reason);
        };
        // A subagent decides through this session's policy on its own thread,
        // so the prompt names it and its row reads as waiting meanwhile.
        let child = rune_agent::acting::seq().and_then(|seq| {
            let board = self.agent_board()?;
            Some((Arc::clone(board), seq, board.name(seq)?))
        });
        let child_header = child
            .as_ref()
            .map(|(_, _, name)| format!("agent {name} asks:"));
        let header = match (child_header, header) {
            (Some(child), Some(question)) => Some(format!("{child} {question}")),
            (child, question) => child.or_else(|| question.map(str::to_owned)),
        };
        let _waiting = AgentWaiting::begin(child.map(|(board, seq, _)| (board, seq)));
        // A session of lines shows as waiting once it takes the answer.
        let _asking = (!self.accessible)
            .then(|| self.asking(&rune_session::live::approval_question(tool, target)));
        self.notify("approval_needed", &format!("approve {tool}: {target}"));
        let (answer, response) = mpsc::sync_channel(1);
        let rememberable = rememberable(tool, target);
        let request = ApprovalRequest {
            tool: tool.to_owned(),
            target: target.to_owned(),
            reason: reason.clone(),
            rememberable,
            project_pattern: rememberable
                .then(|| rune_policy::approval::project_pattern(tool, target))
                .flatten()
                // Hosts are listed in the configuration, not in a rule.
                .filter(|_| tool != hosts::TOOL),
            preview: self
                .approval_preview
                .lock()
                .map(|mut preview| std::mem::take(&mut *preview))
                .unwrap_or_default(),
            header,
            cwd: lock_value(&self.approval_cwd).clone(),
            answer,
        };
        if requests.send(request).is_err() {
            return (
                Outcome::Deny,
                format!("{reason}; approval input is unavailable"),
            );
        }
        loop {
            if self.cancellation.is_cancelled() || rune_agent::acting::stopped() {
                return (Outcome::Deny, format!("{reason}; approval was cancelled"));
            }
            let received = response.recv_timeout(rune_term::shell::POLL_INTERVAL);
            let message = received
                .as_ref()
                .ok()
                .and_then(|answer| answer.message.clone());
            let always = received.as_ref().is_ok_and(|answer| answer.always);
            match received.map(|answer| answer.outcome) {
                Ok(ApprovalOutcome::RunOnce) if !self.cancellation.is_cancelled() => {
                    return (Outcome::Allow, format!("{reason}; approved for this call"));
                }
                Ok(ApprovalOutcome::RememberForSession) if !self.cancellation.is_cancelled() => {
                    if let Ok(mut grants) = self.grants.lock() {
                        grants.insert(SessionGrant::literal(tool, target));
                    }
                    return (
                        Outcome::Allow,
                        format!("{reason}; approved for the rest of this session"),
                    );
                }
                Ok(ApprovalOutcome::AlwaysForProject)
                    if always && !self.cancellation.is_cancelled() =>
                {
                    // A rule that cannot be saved still approves this call.
                    let line = match self.save_project_rule(tool, target) {
                        Ok(_) => None,
                        Err(err) => Some(err.hint().map_or_else(
                            || err.message().to_owned(),
                            |hint| format!("{}\n{hint}", err.message()),
                        )),
                    };
                    if let Some(line) = line {
                        self.checkpoint_notice(line);
                    }
                    return (
                        Outcome::Allow,
                        format!("{reason}; approved for this project"),
                    );
                }
                // Escape cancels the turn before it answers, so a refusal that
                // arrives after a cancel is the cancel, whichever was seen first.
                Ok(_) if self.cancellation.is_cancelled() => {
                    return (Outcome::Deny, format!("{reason}; approval was cancelled"));
                }
                Ok(_) => {
                    return (
                        Outcome::Deny,
                        denial_reason(&reason, tool, message.as_deref()),
                    );
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return (
                        Outcome::Deny,
                        format!("{reason}; approval input was closed"),
                    );
                }
            }
        }
    }

    /// Asks once per session whether commands may use the network, after a
    /// command failed for lack of it. Returns true when the user allowed it,
    /// with the network now on for the rest of the session.
    fn allow_network_after(&self, output: &ToolOutput) -> bool {
        use std::sync::atomic::Ordering;
        let attached = self
            .approval_requests
            .lock()
            .is_ok_and(|slot| slot.is_some());
        if !output.text.contains(rune_tools::shell::NETWORK_NOTICE)
            || self.network.load(Ordering::Relaxed)
            || lock_value(&self.endpoint).offline
            || !attached
            || self.network_asked.swap(true, Ordering::Relaxed)
        {
            return false;
        }
        let _one = self.subagent.as_ref().map(|bridge| bridge.one_decision());
        let (outcome, _) = self.request_approval_with(
            "network",
            "commands in this session",
            "the command failed without network access".to_owned(),
            Some("allow network access for commands in this session? y/n"),
        );
        if outcome != Outcome::Allow {
            return false;
        }
        self.network.store(true, Ordering::Relaxed);
        self.queue_update("Commands now have network access.".to_owned());
        self.checkpoint_notice("shell network: on for this session".to_owned());
        true
    }

    /// The settings the rules are built from, with the user rules as this
    /// session has them.
    fn rule_settings(&self) -> Settings {
        let mut settings = self.permission_settings.clone();
        settings
            .user_rules
            .clone_from(&lock_value(&self.user_rules));
        settings.permission_mode = self.mode();
        settings
    }

    /// The user file approvals are saved to.
    fn user_config_file(&self) -> Option<Utf8PathBuf> {
        self.permission_settings
            .user_config_path
            .clone()
            .or_else(|| {
                self.usage_paths
                    .as_ref()
                    .map(|paths| paths.config_file(std::env::var("RUNE_CONFIG").ok().as_deref()))
            })
    }

    /// Saves an approval as a rule in the user file that allows the same action
    /// in this workspace from now on, and applies it to this session.
    ///
    /// Returns the rule as shown: `allow shell "cargo test *" in {workspace}`.
    /// The rule is never written into the repository.
    fn save_project_rule(&self, tool: &str, target: &str) -> Result<String> {
        let pattern = rune_policy::approval::project_pattern(tool, target).ok_or_else(|| {
            RuneError::new(
                ErrorCode::InvalidField,
                format!("could not save the rule: no rule may be saved for `{target}`"),
            )
        })?;
        let workspace = self.rule_workspace();
        let path = self.user_config_file().ok_or_else(|| {
            RuneError::new(
                ErrorCode::InvalidConfiguration,
                "could not save the rule: there is no user configuration file",
            )
        })?;
        let rule = rune_core::config::ConfiguredRule {
            tool: tool.to_owned(),
            pattern: pattern.clone(),
            decision: rune_core::config::RuleDecision::Allow,
            workspace: Some(workspace.clone()),
            saved: Some(today()),
        };
        let block = project_rule_block(&rule);
        rune_policy::settings::update(&path, |old| {
            let text = format!("{}{block}", old.unwrap_or_default());
            toml::from_str::<rune_core::config::UserConfig>(&text).map_err(|_| {
                RuneError::new(
                    ErrorCode::InvalidConfiguration,
                    format!(
                        "could not save the rule: {path} cannot be extended automatically; add it by hand"
                    ),
                )
                .with_hint(block.trim().to_owned())
            })?;
            Ok(text)
        })?;
        lock_value(&self.rules).push(rune_policy::rules::Rule::allow(
            tool,
            pattern.clone(),
            rune_policy::decision::Layer::User,
        ));
        lock_value(&self.user_rules).push(rule);
        self.checkpoint_notice(format!(
            "saved: allow {tool} \"{pattern}\" in this project ({path})"
        ));
        Ok(project_rule_text(tool, &pattern, &workspace))
    }

    /// The endpoint's credential, for hooks that may present it.
    fn credential(&self) -> String {
        lock_value(&self.endpoint).credential.clone()
    }

    /// The workspace a saved rule is limited to.
    fn rule_workspace(&self) -> Utf8PathBuf {
        self.permission_settings
            .workspace
            .clone()
            .unwrap_or_else(|| rune_policy::trust::canonical_workspace(self.context.workspace()))
    }

    /// Points the session at another model.
    ///
    /// The next request uses it. A turn already running keeps the model it
    /// started with, because its request has already been sent.
    ///
    /// The context window moves with the model only when it is known: a window
    /// left over from a larger model would understate how full the smaller one
    /// is, and a window invented for a model nothing describes would be a guess
    /// presented as a fact.
    fn set_model(&self, model: &str, context_window: Option<u64>, output: Option<u64>) {
        self.leave_model();
        let overlay = self.overlay_id();
        {
            let mut current = lock_model(&self.model);
            model.clone_into(&mut current);
        }
        {
            let mut recent = lock_value(&self.recent_models);
            recent.retain(|used| used != model);
            recent.insert(0, model.to_owned());
            recent.truncate(RECENT_MODELS);
        }
        // Another family's notes change the prefix; the same family keeps it.
        let switch = self.permission_settings.experiments.overlay;
        let next = self.overlay_id();
        if next != overlay
            && (prompt::overlay_active(overlay, switch) || prompt::overlay_active(next, switch))
        {
            self.rebuild_prefix();
        }
        self.effort_noticed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        // What the previous model could see says nothing about this one; the
        // cache is asked for the new model instead.
        self.vision
            .store(false, std::sync::atomic::Ordering::Relaxed);
        if let Some(window) = context_window.filter(|window| *window > 0) {
            self.context_limit
                .store(window, std::sync::atomic::Ordering::Relaxed);
        }
        // Unlike the window, an unknown ceiling is reset: a ceiling left over
        // from a larger model would be refused by a smaller one.
        self.output_limit.store(
            output.unwrap_or_default(),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Remembers the model in use, which another is about to replace. Of several
    /// chosen in a row, the one that held the conversation is kept.
    fn leave_model(&self) {
        let model = self.model_name();
        // Nothing was sent yet, so nothing has to fit.
        if model.is_empty() || self.context_used.load(std::sync::atomic::Ordering::Relaxed) == 0 {
            return;
        }
        lock_value(&self.earlier).get_or_insert_with(|| rune_agent::earlier::Earlier {
            provider: Some(self.provider_name().to_owned()),
            dialect: Box::new(crate::attachments::SharedImages {
                dialect: crate::provider_setup::dialect_for(&self.permission_settings.provider),
                data: Arc::clone(&self.images),
            }),
            endpoint: lock_value(&self.endpoint).clone(),
            effort: self.effective_effort().1,
            compat: self.compat.resolve(&model),
            context_window: self.context_window().filter(|window| *window > 0),
            max_output: self.max_output_tokens(),
            routing: (self.provider_order.clone(), self.provider_strict),
            head_timeout_ms: self.provider_head_timeout_ms(),
            model,
        });
    }

    /// Returns the theme the interface is drawn with.
    fn theme(&self) -> Theme {
        lock_value(&self.theme).clone()
    }

    /// Switches the theme, recolouring the reasoning lane and repainting the
    /// live region in full so no row keeps the old colours.
    fn set_theme(&self, theme: Theme) {
        *lock_value(&self.stream.reasoning_style) = theme.sgr(Slot::Dim, self.depth);
        *lock_value(&self.theme) = theme;
        if let Ok(mut inline) = self.screen.inline.lock() {
            inline.invalidate();
        }
    }

    /// Returns true when the terminal's background is light.
    fn terminal_is_light(&self) -> bool {
        rune_term::theme::terminal_is_light(&self.caps)
    }

    /// Returns how many colors the terminal renders.
    const fn depth(&self) -> ColorDepth {
        self.depth
    }

    /// Returns the model the session is sending to.
    /// Returns the permission mode in force.
    fn mode(&self) -> PermissionMode {
        *self
            .mode
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn model_name(&self) -> String {
        lock_model(&self.model).clone()
    }

    /// The model as the banner and the status line name it, or what is missing.
    fn shown_model(&self) -> String {
        if !self.setup.is_connected() {
            return setup::NOT_CONNECTED.to_owned();
        }
        let model = self.model_name();
        if model.trim().is_empty() {
            return setup::NO_MODEL.to_owned();
        }
        model
    }

    /// The requested effort and the level sent for the current model, after
    /// its default and clamping.
    fn effective_effort(&self) -> (Effort, Effort) {
        let requested = *self
            .effort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (_, traits) = self.compat.resolve(&self.model_name());
        let user_set = self.effort_set.load(std::sync::atomic::Ordering::Relaxed);
        (
            requested,
            rune_net::compat::effective_effort(requested, user_set, &traits),
        )
    }

    /// Returns whether a model has been chosen.
    fn has_model(&self) -> bool {
        !lock_model(&self.model).trim().is_empty()
    }

    /// Returns whether a message has somewhere to go.
    fn can_send(&self) -> bool {
        self.setup.is_connected() && self.has_model()
    }

    /// Adopts a model's real context window, when the endpoint reports one.
    ///
    /// The configured window wins, because a user who declared one is describing
    /// the model they selected and the endpoint may advertise a number that
    /// counts only part of the conversation. When nothing is configured the
    /// endpoint's figure is far better than the compiled default, which
    /// understates a large model so badly that a session looks nearly full
    /// before it has said anything.
    fn adopt_context_window(&self, reported: Option<u64>, configured: bool) {
        if configured {
            return;
        }
        if let Some(window) = reported.filter(|window| *window > 0) {
            self.context_limit
                .store(window, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Reports the running state for the read-only commands.
    ///
    /// Borrowed from live state rather than collected at the start, so a status
    /// line read after `/model` names the model now in effect.
    fn info<'a>(&'a self, provider: &'a str, endpoint: &'a str) -> SessionInfo<'a> {
        let counted = self.counted();
        SessionInfo {
            model: self.model_name(),
            provider,
            endpoint,
            mode: self.mode(),
            effort: self.effective_effort().1,
            session_id: self.session_id_name(),
            workspace: &self.workspace,
            terminal: self.caps.summary(),
            depth: self.depth,
            context_used: self.context_used.load(std::sync::atomic::Ordering::Relaxed),
            context_source: *self
                .context_source
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            context_limit: self
                .context_limit
                .load(std::sync::atomic::Ordering::Relaxed),
            totals: self
                .totals
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            spend_limit: self.spend_limit.lock().ok().and_then(|limit| *limit),
            counted,
        }
    }

    /// Counts what the main model used in the turn that just ended, however it
    /// ended, and returns its estimated cost.
    fn settle_main_usage(&self) -> Option<u64> {
        let (usage, requests) = self.main_usage.take();
        if requests == 0 {
            return None;
        }
        // The model is read back rather than captured at start, so a turn that
        // ran after `/model` is billed to the model that ran.
        self.charge(HelperKind::Main, &self.model(), &usage, requests)
    }

    /// Adds requests to one model, of a turn or of a helper, to the session's
    /// totals and the usage ledger, and returns what they cost.
    ///
    /// A ledger write must never end a session, so a failure is only reported.
    fn charge(
        &self,
        kind: HelperKind,
        model: &str,
        usage: &rune_net::stream::Usage,
        requests: u64,
    ) -> Option<u64> {
        self.charge_at(
            &self.permission_settings.provider,
            kind,
            model,
            usage,
            requests,
        )
    }

    /// Counts a summary under the model that wrote it: the one the conversation
    /// left, `by`, or the session's own.
    fn charge_summary(
        &self,
        usage: &rune_net::stream::Usage,
        by: Option<&rune_agent::earlier::Earlier>,
    ) {
        let left = by.and_then(|by| {
            Some((
                rune_core::config::parse_provider(by.provider.as_ref()?),
                &by.model,
            ))
        });
        match left {
            Some((provider, model)) => {
                self.charge_at(&provider, HelperKind::Compaction, model, usage, 1);
            }
            None => {
                self.charge(HelperKind::Compaction, &self.model(), usage, 1);
            }
        }
        self.absorb_helper_usage();
    }

    /// [`Self::charge`], for requests `provider` served.
    fn charge_at(
        &self,
        provider: &rune_core::config::Provider,
        kind: HelperKind,
        model: &str,
        usage: &rune_net::stream::Usage,
        requests: u64,
    ) -> Option<u64> {
        let cost = self.prices.cost_now(provider.as_str(), model, usage);
        lock_value(&self.totals).record(
            crate::helper_usage::label(kind),
            provider.as_str(),
            model,
            usage,
            cost,
        );
        lock_value(&self.spending)
            .tally(&self.session_id_name())
            .add(provider.as_str(), model, usage, cost);
        if let Some(paths) = &self.usage_paths
            && let Err(error) = crate::helper_usage::append_to_ledger(
                paths, provider, kind, model, usage, requests, cost,
            )
        {
            self.draw_notice(&format!("usage was not recorded: {error}"));
        }
        cost
    }

    /// Writes what a request of the turn used that is no answer of its own.
    fn log_usage(&self, usage: &rune_net::stream::Usage) {
        if let Some(recorder) = &self.recorder {
            let mut recorder = lock_value(recorder);
            if let Err(error) = recorder.usage(usage) {
                recorder.journal_failed(error);
            }
        }
    }

    /// Moves finished helper requests into the session total and the ledger,
    /// and prices what was made before its price was known.
    fn absorb_helper_usage(&self) {
        for (kind, model, usage) in self.helper_usage.drain() {
            self.charge(kind, &model, &usage, 1);
        }
        lock_value(&self.totals).settle(&self.prices);
        lock_value(&self.spending).settle(&self.prices);
    }

    /// The provider requests go to now.
    fn provider_name(&self) -> &str {
        self.permission_settings.provider.as_str()
    }

    /// Returns what the session has cost, as far as it is known.
    fn spend(&self) -> Cost {
        lock_value(&self.totals).cost()
    }

    /// Returns what counts against the spending limit: what this process spent
    /// since it started or since `/new`, whichever sessions it was in. What a
    /// session on screen cost before that is not known.
    fn counted(&self) -> Cost {
        let earlier = lock_value(&self.totals).earlier;
        lock_value(&self.spending).counted().plus(Cost {
            unpriced: earlier,
            ..Cost::default()
        })
    }

    /// Records a path for `@` ranking, when it lies in the workspace.
    fn touch(&self, raw: &str) {
        if let Some(path) = workspace_relative(self.context.workspace(), raw) {
            lock_value(&self.touched).insert(path);
        }
    }

    /// Records the paths a finished file tool named.
    fn touch_tool_paths(&self, call: &turn::PreparedCall) {
        let arguments: serde_json::Value =
            serde_json::from_str(&call.arguments).unwrap_or_default();
        let paths = match call.name.as_str() {
            "read_file" | "edit_file" | "write_file" => arguments
                .get("path")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .into_iter()
                .collect(),
            "apply_patch" => arguments
                .get("input")
                .and_then(serde_json::Value::as_str)
                .map(rune_tools::apply_patch::paths)
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        for path in paths {
            self.touch(&path);
        }
    }

    /// Remembers a file's contents before this session changes it.
    ///
    /// Only the first capture for a path is kept, so an undo returns the file
    /// to the state it was in before the session touched it rather than to some
    /// intermediate state that only makes sense in the middle of a chain.
    fn remember(&self, path: &Utf8Path) {
        let mut undo = self
            .undo
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if undo.contains_key(path) {
            return;
        }
        // A file that is absent or unreadable is recorded as absent, so undoing
        // a creation removes the file and an unreadable file is not silently
        // reported as restored.
        let before = std::fs::read(path).ok();
        if let Some(dir) = lock_value(&self.preimage_dir).as_deref() {
            let number = self
                .preimage_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1);
            if let Err(err) = persist_preimage(dir, number, path, before.as_deref()) {
                self.checkpoint_notice(format!(
                    "the undo record for {path} was not saved: {}",
                    err.message()
                ));
            }
        }
        undo.insert(path.to_owned(), before);
    }

    /// Says once, before the first command runs, that changes made by commands
    /// cannot be undone in a session without a repository. Returns whether it
    /// was said now.
    fn note_command_without_repository(&self) -> bool {
        if lock_value(&self.preimage_dir).is_none()
            || self
                .command_notice_shown
                .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return false;
        }
        self.checkpoint_notice(NO_REPOSITORY_NOTICE.to_owned());
        true
    }

    /// Undoes or redoes through the session's checkpoints, or previews an undo.
    ///
    /// None when the session has no checkpoints, so the per-file record is used.
    fn checkpoint_restore(&self, ask: RestoreAsk, dry_run: bool) -> Option<Vec<String>> {
        let checkpoints = self.checkpoints.as_ref()?;
        let (lines, update) = crate::checkpoint::undo_or_redo(checkpoints, ask, dry_run);
        if let Some(update) = update {
            queue(&self.pending_updates, PendingUpdate::files(update));
        }
        Some(lines)
    }

    /// Waits until the checkpoints asked for are recorded, before another
    /// session's log takes the place of this one's.
    fn settle_checkpoints(&self) {
        if let Some(checkpoints) = &self.checkpoints {
            checkpoints.settle();
        }
    }

    /// Goes on under the id of another session, with its checkpoints.
    fn follow_session(&self, paths: &Paths, id: &SessionId, same_files: bool) {
        self.set_session_id(id.as_str());
        self.review.begin_conversation();
        if let Some(checkpoints) = &self.checkpoints {
            checkpoints.follow_log(paths, id, same_files);
            // Its turns are counted anew, so the next one is waited for again.
            self.checkpoint_waited
                .store(0, std::sync::atomic::Ordering::SeqCst);
            return;
        }
        // What the session left behind changed is no longer this one's to undo.
        let loaded = lock_value(&self.preimage_dir)
            .as_mut()
            .map(|dir| {
                *dir = paths.session_dir(id).join("preimages");
                load_preimages(dir)
            })
            .unwrap_or_default();
        for notice in loaded.notices {
            self.checkpoint_notice(notice);
        }
        *lock_value(&self.undo) = loaded.undo;
        self.preimage_count
            .store(loaded.count, std::sync::atomic::Ordering::SeqCst);
    }

    /// Restores the workspace to its state before `turn`, or lists what that would change.
    fn restore_before_turn(
        &self,
        turn: u64,
        dry_run: bool,
        force: bool,
    ) -> Result<crate::checkpoint::RestoreReport> {
        use crate::checkpoint::{RestoreReport, RestoreRequest};
        let Some(checkpoints) = &self.checkpoints else {
            return Err(RuneError::new(
                ErrorCode::Unsupported,
                "this session has no checkpoints to restore",
            ));
        };
        let outcome = checkpoints.restore(
            |timeline| {
                let start = timeline
                    .before_turn(turn)
                    .ok_or_else(|| no_checkpoint(turn))?;
                Ok(Some(RestoreRequest {
                    turn,
                    target: start.tree,
                    direction: rune_session::event::RestoreDirection::Turn,
                    by_id: false,
                }))
            },
            force,
            dry_run,
        )?;
        let Some((_, report)) = outcome else {
            return Err(no_checkpoint(turn));
        };
        if !dry_run && matches!(report, RestoreReport::Done(_)) {
            let line = format!("Files were restored to their state before turn {turn}.");
            queue(&self.pending_updates, PendingUpdate::files(line));
        }
        Ok(report)
    }

    /// Returns whether anything is available to undo.
    fn can_undo(&self) -> bool {
        !self
            .undo
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    /// Describes the current-to-original changes without consuming undo records.
    fn preview_undo(&self) -> Vec<String> {
        let undo = self
            .undo
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if undo.is_empty() {
            return vec!["nothing to undo: this session has not changed any file".to_owned()];
        }
        let mut lines = vec!["undo preview (files and mutation journal unchanged)".to_owned()];
        for (path, original) in undo.iter() {
            let current = match preview_snapshot(path) {
                Ok(bytes) => bytes,
                Err(err) => {
                    lines.push(format!("`{path}` could not be previewed: {err}"));
                    continue;
                }
            };
            lines.push(format!(
                "would {} {path}",
                if original.is_some() {
                    "restore"
                } else {
                    "remove"
                }
            ));
            lines.extend(undo_diff(path, current.as_deref(), original.as_deref()));
        }
        lines
    }

    /// Puts every changed file back and forgets the record.
    ///
    /// Returns one line per file, describing what was done, or a failure
    /// naming the file that could not be restored. Files are restored before
    /// the record is cleared, so a failure leaves the rest still undoable.
    fn undo(&self) -> Result<Vec<String>> {
        let mut undo = self
            .undo
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut report = Vec::with_capacity(undo.len());
        let mut done: Vec<Utf8PathBuf> = Vec::with_capacity(undo.len());
        for (path, before) in undo.iter() {
            match before {
                Some(bytes) => {
                    std::fs::write(path, bytes).map_err(|err| {
                        RuneError::new(
                            ErrorCode::Internal,
                            format!("`{path}` could not be restored: {err}"),
                        )
                    })?;
                    report.push(format!("restored {path}"));
                }
                None => {
                    // A file that did not exist before is removed, which is what
                    // undoing its creation means.
                    match std::fs::remove_file(path) {
                        Ok(()) => report.push(format!("removed {path}")),
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                            report.push(format!("{path} was already gone"));
                        }
                        Err(err) => {
                            return Err(RuneError::new(
                                ErrorCode::Internal,
                                format!("`{path}` could not be removed: {err}"),
                            ));
                        }
                    }
                }
            }
            done.push(path.clone());
        }
        for path in done {
            undo.remove(&path);
        }
        // Everything recorded was put back, so the saved pre-images are spent.
        if let Some(dir) = lock_value(&self.preimage_dir).as_deref() {
            let _ = std::fs::remove_dir_all(dir);
            self.preimage_count
                .store(0, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(report)
    }

    /// Records how large the conversation has become.
    ///
    /// Takes the largest reading rather than summing them. Each turn resends
    /// the whole conversation, so an input count already includes every earlier
    /// turn: adding them counts the same history once per turn, which is what
    /// made a session appear to fill its window several times over.
    fn record_context_size(&self, used: u64) {
        if used == 0 {
            return;
        }
        let mut source = self
            .context_source
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if source.take().is_some() {
            // The first live reading supersedes the resume estimate, even when
            // the saved per-turn usage overestimated a multi-request turn.
            self.context_used
                .store(used, std::sync::atomic::Ordering::Relaxed);
        } else {
            self.context_used
                .fetch_max(used, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Labels byte-derived readings separately from observed provider usage.
    fn record_context_estimate(&self, used: u64) {
        let mut source = self
            .context_source
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.context_used
            .store(used, std::sync::atomic::Ordering::Relaxed);
        *source = Some("request bytes");
    }

    /// Estimates the current conversation, including instructions and tools.
    fn estimate_context(&self, history: &History) -> Result<()> {
        let mut plan = rune_net::provider::RequestPlan::new(self.model());
        plan.instructions = self.instructions();
        plan.messages = history.to_messages();
        plan.tools = self.tools();
        plan.tool_choice = if plan.tools.is_empty() {
            rune_net::provider::ToolChoice::None
        } else {
            rune_net::provider::ToolChoice::Auto
        };
        plan.parallel_tool_calls = self
            .limits
            .get(rune_core::budget::LimitName::ParallelToolCalls)
            .value()
            != Some(1);
        plan.effort = Host::effort(self);
        plan.fast_mode = self.fast_mode;
        plan.provider_order.clone_from(&self.provider_order);
        plan.provider_strict = self.provider_strict;
        self.record_context_estimate(request_estimate(self, &plan, history.anchor())?.input_tokens);
        Ok(())
    }

    /// Missing counts stay estimates; explicit zero usage is still a report.
    fn record_context_usage(
        &self,
        history: &History,
        usage: &rune_net::stream::Usage,
    ) -> Result<()> {
        if let (Some(input), Some(output)) = (usage.input_tokens, usage.output_tokens) {
            let used = input.saturating_add(output);
            if used == 0 {
                self.forget_context();
            } else {
                self.record_context_size(used);
            }
            Ok(())
        } else {
            self.estimate_context(history)
        }
    }

    /// Captures new turns before compaction can remove them from model context.
    fn capture_history(&self, history: &History) {
        let start = self
            .transcript_history_len
            .load(std::sync::atomic::Ordering::Relaxed)
            .min(history.len());
        self.transcript
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(history_entries(&history.turns()[start..]));
        self.transcript_history_len
            .store(history.len(), std::sync::atomic::Ordering::Relaxed);
        *lock_value(&self.results) = Some(history.result_store().clone());
    }

    /// Forgets the context reading, for a conversation that has been replaced.
    fn forget_context(&self) {
        *self
            .context_source
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.context_used
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }

    /// Returns the identifier of the session now running.
    /// Runs `body` with what tool hooks need from this session.
    fn with_tool_hooks<T>(&self, body: impl FnOnce(&crate::hooks::ToolHooks<'_>) -> T) -> T {
        let session_id = self.session_id_name();
        let turn = self.turn_number();
        let warn = |message: &str| self.draw_notice(&format!("warning: {message}"));
        let check = || self.context.check_cancelled();
        let limits = Host::limits(self);
        let workspace = rune_agent::acting::workspace(self.context.workspace());
        body(&crate::hooks::ToolHooks {
            hooks: &self.hooks,
            envelope: crate::hooks::Envelope {
                session_id: &session_id,
                cwd: &workspace,
                turn,
            },
            cancellation: &self.cancellation,
            check: &check,
            warn: &warn,
            credential: &self.credential(),
            max_result_bytes: usize::try_from(
                limits.get_bytes(rune_core::LimitName::MaxToolResultBytes),
            )
            .unwrap_or(usize::MAX),
        })
    }

    /// Runs `body` with what event hooks need from this session.
    fn with_event_hooks<T>(
        &self,
        cancellation: &Cancellation,
        body: impl FnOnce(&crate::hooks::EventHooks<'_>) -> T,
    ) -> T {
        let session_id = self.session_id_name();
        let warn = |message: &str| self.draw_notice(&format!("warning: {message}"));
        body(&crate::hooks::EventHooks {
            hooks: &self.hooks,
            envelope: crate::hooks::Envelope {
                session_id: &session_id,
                cwd: self.context.workspace(),
                turn: self.turn_number(),
            },
            cancellation,
            warn: &warn,
            credential: &self.credential(),
        })
    }

    /// How long the turn now running has run.
    fn turn_elapsed(&self) -> std::time::Duration {
        self.turn_started
            .lock()
            .ok()
            .and_then(|started| *started)
            .map(|started| started.elapsed())
            .unwrap_or_default()
    }

    /// Raises a desktop notification with `body` when the user is not looking
    /// at the terminal. Written on its own, outside any frame.
    fn notify_unfocused(&self, focus: Tri, ran: std::time::Duration, body: &str) {
        if self.notify_channel == Channel::None || !should_notify(focus, ran) {
            return;
        }
        self.show(&rune_term::notify::sequence(
            self.notify_channel,
            "rune",
            body,
            self.caps.tmux,
        ));
    }

    /// Notifies an unfocused user that the turn ended, `finished` or `failed`.
    fn notify_turn_end(&self, focus: Tri, ran: std::time::Duration, how: &str) {
        let directory = Utf8Path::new(&self.workspace)
            .file_name()
            .unwrap_or_default();
        self.notify_unfocused(focus, ran, &format!("{how} in {directory}"));
    }

    fn turn_number(&self) -> u64 {
        self.recorder.as_ref().map_or(0, |recorder| {
            recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .turn_number()
        })
    }

    /// Runs `notification` hooks without waiting for them. A failure is shown
    /// with the next turn.
    fn notify(&self, kind: &str, message: &str) {
        let notices = Arc::clone(&self.hook_notices);
        crate::hooks::Detached {
            hooks: self.hooks.clone(),
            session_id: self.session_id_name(),
            cwd: self.context.workspace().to_owned(),
            turn: self.turn_number(),
            credential: self.credential(),
        }
        .notify(kind, message, move |message| {
            notices
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(format!("warning: {message}"));
        });
    }

    /// Moves failures of detached hooks into the transcript.
    fn show_hook_notices(&self) {
        let pending = std::mem::take(
            &mut *self
                .hook_notices
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for line in pending {
            self.checkpoint_notice(line);
        }
    }

    /// Runs `session_end` hooks, writing failures to standard error, since
    /// the terminal region is gone by then.
    fn end_session(&self, reason: &str) {
        let session_id = self.session_id_name();
        let warn = |message: &str| {
            let _ = writeln!(std::io::stderr(), "warning: {message}");
        };
        // A fresh token: a session ended by cancelling still runs its hooks.
        let cancellation = Cancellation::new();
        crate::hooks::EventHooks {
            hooks: &self.hooks,
            envelope: crate::hooks::Envelope {
                session_id: &session_id,
                cwd: self.context.workspace(),
                turn: self.turn_number(),
            },
            cancellation: &cancellation,
            warn: &warn,
            credential: &self.credential(),
        }
        .observe(
            rune_core::config::HookEvent::SessionEnd,
            &crate::hooks::payload("reason", reason),
        );
    }

    fn session_id_name(&self) -> String {
        self.session_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Points the status line at a new session.
    fn set_session_id(&self, id: &str) {
        // Children belong to the conversation that started them.
        if let Some(bridge) = &self.subagent {
            bridge.forget();
        }
        let mut slot = self
            .session_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        id.clone_into(&mut slot);
    }

    /// Returns the status line for the current state.
    #[cfg(test)]
    fn status_line(&self, width: usize) -> String {
        self.status_line_in(width, None)
    }

    /// Returns the footer rows, with `ui` naming an open menu or picker; absent,
    /// the hints follow whether a turn is running.
    fn status_line_in(&self, width: usize, ui: Option<UiState>) -> String {
        let running = self
            .turn_started
            .lock()
            .is_ok_and(|started| started.is_some());
        let (_, effort) = self.effective_effort();
        // Read once: a guard taken inside the literal below would last the
        // whole statement.
        let provider_retry = *lock_value(&self.provider_retry);
        let retry_waiting = provider_retry.is_some_and(|retry| retry.delay.is_some());
        let approval_hint = *lock_value(&self.approval_hint);
        let offline = lock_value(&self.endpoint).offline;
        let agents = self.footer_agents();
        let state = FooterState {
            provider_retry,
            model: self.shown_model(),
            permission_mode: self.mode(),
            planning: self.planning.load(std::sync::atomic::Ordering::Relaxed),
            unsandboxed: self.unsandboxed,
            workspace: self.workspace.clone(),
            context_used: self.context_used.load(std::sync::atomic::Ordering::Relaxed),
            context_source: *self
                .context_source
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            context_limit: self
                .context_limit
                .load(std::sync::atomic::Ordering::Relaxed),
            session_id: self
                .session_id
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            // A server nobody publishes prices for would say nothing but
            // "unknown" for as long as it is used; `/cost` says it once.
            cost: crate::chatgpt::short_cost(
                self.spend()
                    .words(rune_net::cost::short_dollars)
                    .filter(|cost| {
                        cost != rune_net::cost::UNKNOWN
                            || rune_net::models_dev::catalog_key(self.provider_name()).is_some()
                    }),
                self.provider_name(),
            ),
            ui: ui.unwrap_or(if running {
                UiState::Running
            } else {
                UiState::Idle
            }),
            // Shown only when each fits whole; the newline key is the lowest priority.
            idle_hints: {
                let mut hints = if self.accessible {
                    vec![self.caps.newline_hint()]
                } else {
                    vec!["@ files", "shift-tab mode", self.caps.newline_hint()]
                };
                if self.on_chip.load(std::sync::atomic::Ordering::Relaxed) {
                    hints.insert(0, "ctrl-o expands the paste");
                }
                hints
            },
            running_hints: {
                let mut hints = Vec::new();
                if retry_waiting {
                    hints.push("esc cancels");
                }
                hints.push("tab queue");
                if agents > 0 {
                    hints.push("ctrl-x agents");
                }
                if self.lanes_pending() {
                    hints.push("alt-up edit queued");
                }
                hints
            },
            gesture_hint: if running && ui.is_none_or(|ui| ui == UiState::Running) {
                self.escape_hint()
            } else if ui == Some(UiState::Approval) {
                approval_hint
            } else {
                None
            },
            fields: Some(lock_value(&self.statusline).clone()),
            branch: lock_value(&self.branch).clone(),
            effort: (effort != Effort::Auto).then(|| effort.to_string()),
            queued: lock_value(&self.queued).len(),
            net: self.network.load(std::sync::atomic::Ordering::Relaxed) && !offline,
            mcp: self.mcp.as_ref().map(|client| client.server_count()),
            tasks: self.background_tasks().len(),
            agents,
        };
        let layout = footer::solve(
            (
                u16::try_from(width).unwrap_or(80),
                self.screen
                    .height
                    .load(std::sync::atomic::Ordering::Relaxed),
            ),
            1,
            false,
            footer::DEFAULT_MINIMUM_ROWS,
        );
        footer::render(&state, &layout, &self.theme(), width, self.depth).join("\n")
    }

    /// Returns the line the activity line should show for a finished turn.
    #[must_use]
    pub fn activity_line(outcome: &turn::TurnOutcome) -> Option<String> {
        match outcome.stop_reason {
            StopReason::ObjectiveBudget => {
                Some(String::from("exhausted the objective token budget"))
            }
            StopReason::StepLimit => Some(String::from("reached the step limit")),
            StopReason::Cancelled => Some(String::from("interrupted")),
            _ => None,
        }
    }

    /// Returns the footer rows for the current state, then the messages
    /// waiting for a turn, so those sit directly above the prompt.
    fn status_rows(&self, ui: Option<UiState>) -> Vec<String> {
        let width = usize::from(self.width());
        let mut rows: Vec<String> = self
            .status_line_in(width, ui)
            .lines()
            .map(str::to_owned)
            .collect();
        rows.extend(self.pinned_plan(width));
        rows.extend(self.lane_rows(width));
        rows
    }

    /// Returns the rows of the plan pinned above the prompt, or none when it
    /// is hidden, finished, or the session is accessible.
    fn pinned_plan(&self, width: usize) -> Vec<String> {
        if self.accessible || !self.plan_visible.load(std::sync::atomic::Ordering::Relaxed) {
            return Vec::new();
        }
        let plan = lock_value(&self.plan).clone();
        let Some(plan) = plan else {
            return Vec::new();
        };
        let sgr = |slot| self.theme().sgr(slot, self.depth);
        pinned_plan_rows(
            &plan,
            width,
            &sgr(Slot::Dim),
            &sgr(Slot::Accent),
            self.ascii,
        )
    }

    /// Shows or hides the pinned plan.
    fn toggle_plan(&self) {
        let _ = self
            .plan_visible
            .fetch_xor(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// The subagents of the current turn, when the session can start any.
    fn agent_board(&self) -> Option<&Arc<crate::agent_board::Board>> {
        self.subagent.as_ref().map(|bridge| bridge.board())
    }

    /// How many subagents are still working.
    fn running_agents(&self) -> usize {
        self.agent_board().map_or(0, |board| board.running())
    }

    /// The subagents the footer chip counts. Accessible output announces each
    /// child as a line instead.
    fn footer_agents(&self) -> usize {
        if self.accessible {
            0
        } else {
            self.running_agents()
        }
    }

    /// Forgets the subagents that ended, as a new turn starts.
    fn clear_finished_agents(&self) {
        if let Some(board) = self.agent_board() {
            board.clear_finished();
        }
    }

    /// Returns the commands the shell keeps running, oldest first.
    fn background_tasks(&self) -> Vec<rune_tools::BackgroundTask> {
        self.registry
            .get("shell")
            .map(rune_tools::Tool::background)
            .unwrap_or_default()
    }

    /// Stops one background command through the same policy and tool as the
    /// model's calls, and draws the result as a tool row. A rule that denies
    /// the stop still applies.
    fn stop_task(&self, id: &str) {
        let arguments = serde_json::json!({ "action": "stop", "session_id": id });
        let call = turn::PreparedCall {
            id: String::from("user-stop"),
            name: String::from("shell"),
            arguments: arguments.to_string(),
        };
        let target = turn::permission_target_for(&self.registry, "shell", &arguments);
        let (outcome, reason) = self.decide_with_arguments("shell", target.as_deref(), &arguments);
        // Choosing `stop` in the picker is the user's answer to an ask.
        if outcome == Outcome::Deny {
            self.emit(Event::ToolDenied { call, reason });
            return;
        }
        self.emit(Event::ToolStarted {
            call: call.clone(),
            activity: rune_tools::Activity::Execute,
        });
        let started = std::time::Instant::now();
        let output = match self.execute("shell", &arguments) {
            Ok(output) => output,
            Err(err) => ToolOutput::from_error(&err),
        };
        self.emit(Event::ToolFinished {
            call,
            output,
            elapsed: started.elapsed(),
        });
    }

    /// Returns true when a steering or queued message can be taken back.
    fn lanes_pending(&self) -> bool {
        !lock_value(&self.pending_steer).is_empty() || !lock_value(&self.queued).is_empty()
    }

    /// Returns one dim row per pending steering message, then one per queued
    /// message, at most three in all, then how many more remain.
    fn lane_rows(&self, width: usize) -> Vec<String> {
        const SHOWN: usize = 3;
        const CUT: usize = 60;
        let steering = lock_value(&self.pending_steer).clone();
        let queued: Vec<String> = lock_value(&self.queued)
            .iter()
            .map(|message| message.text.clone())
            .collect();
        let ellipsis = if self.ascii { "..." } else { "\u{2026}" };
        let preview = |text: &str| {
            let flat: String = transcript::sanitize(text)
                .chars()
                .map(|ch| if ch.is_whitespace() { ' ' } else { ch })
                .collect();
            if flat.chars().count() > CUT {
                let mut cut: String = flat.chars().take(CUT).collect();
                cut.push_str(ellipsis);
                cut
            } else {
                flat
            }
        };
        let mut texts: Vec<String> = steering
            .iter()
            .map(|text| format!("steering: {}", preview(text)))
            .chain(queued.iter().enumerate().map(|(index, text)| {
                format!("queued {}: {}", index.saturating_add(1), preview(text))
            }))
            .collect();
        if texts.len() > SHOWN {
            let more = texts.len().saturating_sub(SHOWN);
            texts.truncate(SHOWN);
            texts.push(format!("and {more} more"));
        }
        let theme = self.theme();
        let dim = theme.sgr(Slot::Dim, self.depth);
        let reset = rune_term::engine::Style::RESET;
        texts
            .iter()
            .map(|text| {
                let (fitted, _) = rune_term::width::truncate_to_width(text, width);
                format!("{dim}{fitted}{reset}")
            })
            .collect()
    }

    /// Reads the workspace's branch again, since a turn may have switched it.
    fn refresh_branch(&self) {
        *lock_value(&self.branch) = git_branch(Utf8Path::new(&self.workspace));
    }

    /// Waits, once per turn, for the start snapshot before a tool that can change files.
    fn wait_for_checkpoint(&self, name: &str) {
        let Some(checkpoints) = &self.checkpoints else {
            return;
        };
        if self
            .registry
            .get(name)
            .is_none_or(rune_tools::Tool::is_read_only)
        {
            return;
        }
        let turn = checkpoints.turn();
        let waited = self
            .checkpoint_waited
            .swap(turn, std::sync::atomic::Ordering::SeqCst);
        if waited != turn && !checkpoints.wait_for_start(CHECKPOINT_WAIT) {
            self.checkpoint_notice(format!(
                "checkpoint for turn {turn} was not ready; restoring this turn may be incomplete"
            ));
        }
        self.show_checkpoint_notices();
    }

    /// Moves the checkpoint worker's pending lines into the transcript.
    fn show_checkpoint_notices(&self) {
        let pending = std::mem::take(
            &mut *self
                .checkpoint_notices
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for line in pending {
            self.checkpoint_notice(line);
        }
    }

    fn checkpoint_notice(&self, line: String) {
        if rune_agent::acting::seq().is_some() {
            return self.draw_notice(&line);
        }
        let mut lines = self.narration_rows();
        lines.extend(self.entry_rows(&[Entry::notice(line)]));
        self.commit_lines(&lines);
    }

    /// Shows a one-time hint as a dim committed row, at most one per turn.
    fn offer_hint(&self, hint: crate::hints::Hint) {
        use std::sync::atomic::Ordering;
        if self.hint_shown.load(Ordering::Relaxed) {
            return;
        }
        // Line input has no Tab, Ctrl-O or Escape gestures, so only the hint
        // about typed text applies there.
        if self.accessible && hint != crate::hints::Hint::Mention {
            return;
        }
        let Some(text) = lock_value(&self.hints).offer(hint) else {
            return;
        };
        self.hint_shown.store(true, Ordering::Relaxed);
        if self.accessible {
            self.commit_lines(&[format!("Hint: {text}")]);
            return;
        }
        let dim = self.theme().sgr(Slot::Dim, self.depth);
        self.commit_lines(&[styled(&dim, &format!("hint: {text}"))]);
    }

    /// Why an image cannot be attached now, when it cannot.
    fn image_refusal(&self) -> Option<String> {
        let refused =
            !self.dialect.capabilities().images || *lock_value(&self.model_vision) == Some(false);
        refused.then(|| {
            format!(
                "{} does not accept images; /model switches to one that does",
                self.model_name()
            )
        })
    }

    /// Forgets the saved draft: it was sent, or the session is ending.
    fn clear_draft(&self) {
        if let Some(autosave) = lock_value(&self.autosave).as_mut() {
            autosave.clear();
        }
    }

    /// Records that a hinted feature was used, so its hint stops.
    fn hint_used(&self, hint: crate::hints::Hint) {
        lock_value(&self.hints).used(hint);
    }

    /// Refuses another request once the session has spent its limit.
    ///
    /// Spend is what earlier turns were priced at, so the request that crosses
    /// the limit completes and the one after it is refused.
    fn check_spend(&self) -> Result<()> {
        self.check_spend_with(0)
    }

    /// [`Self::check_spend`], with `unsettled` spent beyond the totals.
    fn check_spend_with(&self, unsettled: u64) -> Result<()> {
        self.absorb_helper_usage();
        let limit = self.spend_limit.lock().ok().and_then(|limit| *limit);
        let spent = match self.counted().known {
            None if unsettled == 0 => None,
            spent => Some(spent.unwrap_or_default().saturating_add(unsettled)),
        };
        rune_agent::spend_limit::check(spent, limit, "session").map_err(|err| {
            err.with_hint("raise it with /budget <dollars> or session_spend_cents, or start /new")
        })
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
    let opening = match saved_prefix {
        Some(saved) => Opening {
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
            tools: saved.tools,
        },
        None => Opening {
            instructions: prompt.instructions,
            stable_len: prompt.stable_len,
            tools,
            mapped: prompt::MappedInstructions::default(),
            watched: context_watch::Watched::of(
                &config.workspace,
                &config.paths.config_root,
                settings.context,
            ),
        },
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
        cache_key: Mutex::default(),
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
        instructions: Mutex::new(opening.instructions),
        stable_instructions_len: std::sync::atomic::AtomicUsize::new(opening.stable_len),
        frozen_objective: Mutex::new(FrozenObjective::Unread),
        pending_updates: Mutex::new(Vec::new()),
        user_shell: Mutex::new(Vec::new()),
        watched: Mutex::new(opening.watched),
        instruction_sizes: Mutex::new(instruction_sizes),
        mapped: opening.mapped,
        tools: opening.tools,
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
        queued: Mutex::new(std::collections::VecDeque::new()),
        model_ids: Mutex::new(Vec::new()),
        recent_models: Mutex::new(vec![settings.model.clone()]),
        last_failed: Mutex::new(interrupted.map(|text| (text, Recovery::None))),
        continue_offer: Mutex::new(unfinished),
        refusal: Mutex::new(None),
        plan: Mutex::new(None),
        plan_visible: std::sync::atomic::AtomicBool::new(terminal_height() >= PLAN_PIN_MIN_HEIGHT),
        files: crate::file_index::SharedIndex::default(),
        touched: Mutex::new(std::collections::BTreeSet::new()),
        cleared: Mutex::new(std::collections::VecDeque::new()),
        escape_armed: Mutex::new(None),
        on_chip: std::sync::atomic::AtomicBool::new(false),
        pending_steer: Mutex::new(Vec::new()),
        events: Arc::new(Mutex::new(Vec::new())),
        goal_judge: std::sync::atomic::AtomicBool::new(false),
        provider_retry: Mutex::new(None),
        context_used: std::sync::atomic::AtomicU64::new(initial_context),
        prices,
        vision: std::sync::atomic::AtomicBool::new(false),
        tool_images: crate::attachments::ToolImages::default(),
        network: std::sync::atomic::AtomicBool::new(settings.shell_network),
        network_asked: std::sync::atomic::AtomicBool::new(false),
        spend_limit: Mutex::new(
            settings
                .limits
                .get(rune_core::budget::LimitName::SessionSpendCents)
                .value()
                .map(|cents| cents.saturating_mul(10_000)),
        ),
        output_limit: std::sync::atomic::AtomicU64::new(
            model_limits.max_output.unwrap_or_default(),
        ),
        context_source: Mutex::new(context_source),
        context_limit: std::sync::atomic::AtomicU64::new(
            model_limits.context_window.unwrap_or_default(),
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
        echo_as: Mutex::new(None),
        autosave: Mutex::new(None),
        images: Arc::clone(&session_images),
        next_image: std::sync::atomic::AtomicU64::new(1),
        model_vision: Mutex::new(None),
        pending_images: Mutex::new(Vec::new()),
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
        main_usage: crate::helper_usage::MainUsage::default(),
        totals: Mutex::new(initial_totals),
        spending: Mutex::default(),
        undo: Mutex::new(resumed_undo),
        checkpoints,
        checkpoint_waited: std::sync::atomic::AtomicU64::new(0),
        checkpoint_notices,
        preimage_dir: Mutex::new(preimage_dir),
        preimage_count: std::sync::atomic::AtomicUsize::new(preimage_count),
        command_notice_shown: std::sync::atomic::AtomicBool::new(false),
        hook_notices: Arc::default(),
        approval_requests: Mutex::new(None),
        approval_preview: Mutex::new(Vec::new()),
        approval_cwd: Mutex::new(None),
        approval_hint: Mutex::new(None),
        grants: Mutex::new(Grants::new()),
        last_plan: Mutex::new(None),
        asides: Arc::default(),
        warming: Arc::default(),
        warm_interval: crate::cache_warming::WARM_INTERVAL,
        pending_model: Mutex::new(None),
        earlier: Mutex::new(None),
        ignored_reported: Mutex::new(std::collections::BTreeSet::new()),
        agent: Mutex::new(settings.agent.clone()),
        frozen_agent: Mutex::new(
            settings
                .agent
                .as_ref()
                .and_then(crate::agent_profiles::instructions_block),
        ),
        setup: setup::Setup::new(config.connected),
        planning: std::sync::atomic::AtomicBool::new(false),
        typed_command: std::sync::atomic::AtomicBool::new(false),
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
        *lock_value(&host.autosave) = place;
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
                            *lock_value(&host.echo_as) = Some("/init".to_owned());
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
                        lock_value(&host.spending).begin(
                            &host.session_id_name(),
                            lock_value(&recorder).turn_number(),
                            &std::mem::take(&mut *lock_value(&host.totals)),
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
                        if let Ok(mut grants) = host.grants.lock() {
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
                                lock_value(&host.spending).open(
                                    (source.as_str(), turns),
                                    &lock_value(&host.totals),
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
                let image_files = std::mem::take(&mut *lock_value(&host.pending_images));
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
                    let shown = lock_value(&host.echo_as)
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
                let totals = lock_value(&host.totals).clone();
                lock_value(&host.spending).turn_begins(turn_number, totals);
                if let Some(checkpoints) = &host.checkpoints {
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
                        if let Some(checkpoints) = &host.checkpoints {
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
                if let Some(checkpoints) = &host.checkpoints {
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
                            lock_value(&host.watched).refresh(&path);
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
            let next = || lock_value(&host.queued).pop_front();
            let input = if let Some(text) = retry_next.take() {
                Input::Prompt(text)
            } else if std::mem::take(&mut pick_first) {
                setup::pick_model()
            } else if let Some(input) = setup::send_held(&host, &mut reader) {
                input
            } else if let Some(message) = next() {
                *lock_value(&host.pending_images) = message.files();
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

/// Returns whether a command changes what the next request starts with, or
/// ends the session, so warming the last request's cache is no longer useful.
fn ends_warming(handled: &Handled) -> bool {
    matches!(
        handled,
        Handled::Exit
            | Handled::NewSession
            | Handled::Resume(_)
            | Handled::Rewind(_)
            | Handled::SetModel(_)
            | Handled::PickModel
            | Handled::Compact
            | Handled::Reload
    )
}

/// Runs with canonical line input, reading only explicit approval and question
/// responses during a turn. Completed replies are settled once by the caller.
fn run_turn_accessible(
    history: &mut History,
    host: &SessionHost,
    input: &mut dyn InputSource,
) -> Steered<turn::TurnOutcome> {
    run_accessible(history, host, input, |taken| {
        host.run_turn(taken)
            .and_then(turn::TurnOutcome::into_strict)
    })
}

/// Runs `work` on its own thread, answering approvals and questions from
/// canonical line input meanwhile.
fn run_accessible<T: Send>(
    history: &mut History,
    host: &SessionHost,
    input: &mut dyn InputSource,
    work: impl FnOnce(&mut History) -> Result<T> + Send,
) -> Steered<T> {
    host.cancellation.reset();
    host.fresh_turn_context();
    host.clear_finished_agents();
    let (requests, pending) = mpsc::channel();
    *host
        .approval_requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(requests);
    let (questions, pending_questions) = mpsc::channel();
    *host
        .questions
        .requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(questions);
    let (outcome, diagnostic) = run_on_worker(history, work, || {
        if let Ok(request) = pending.try_recv() {
            if !set_typed_aside(host, input) {
                let _ = request.answer.send(ApprovalOutcome::Deny.into());
                return;
            }
            let _asking = host.asking(&rune_session::live::approval_question(
                &request.tool,
                &request.target,
            ));
            let mut lines = approval_lines(&request, usize::MAX);
            lines.push(if request.rememberable {
                "type y to run once, a to allow for this session, or anything else to deny"
                    .to_owned()
            } else {
                "type y to run once, or anything else to deny".to_owned()
            });
            host.show(&transcript::append_lines(&transcript::accessible_lines(&[
                Entry::notice(lines.join("\n")),
            ])));
            let answer = match input.next_answer() {
                Ok(Some(line))
                    if matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") =>
                {
                    ApprovalOutcome::RunOnce
                }
                Ok(Some(line))
                    if request.rememberable
                        && matches!(line.trim().to_ascii_lowercase().as_str(), "a" | "always") =>
                {
                    ApprovalOutcome::RememberForSession
                }
                _ => ApprovalOutcome::Deny,
            };
            let _ = request.answer.send(answer.into());
        } else if let Ok(request) = pending_questions.try_recv() {
            let answer = if set_typed_aside(host, input) {
                let _asking = host.asking(&questions_line(&request.questions));
                collect_accessible_questions(&request.questions, host, input)
            } else {
                Ok(Answer::Cancelled)
            };
            let _ = request.answer.send(answer);
        } else {
            take_typed(host, input, rune_term::shell::POLL_INTERVAL);
        }
    });
    *host
        .approval_requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    *host
        .questions
        .requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    Steered::alone(outcome, diagnostic)
}

/// Takes in a line typed while a turn runs, if one arrives within `wait`.
///
/// Anything but `/cancel` waits for the turn to end: a prompt typed ahead stays
/// the next prompt.
fn take_typed(host: &SessionHost, input: &mut dyn InputSource, wait: std::time::Duration) -> bool {
    let line = match input.poll_line(wait) {
        Ok(rune_term::shell::Polled::Line(line)) => line,
        Ok(rune_term::shell::Polled::Nothing) => return false,
        // An input that has ended says so at once, however often it is asked.
        Ok(rune_term::shell::Polled::End) | Err(_) => {
            std::thread::sleep(wait);
            return false;
        }
    };
    if line.trim() == "/cancel" {
        host.interrupt();
        host.show(&transcript::append_lines(&transcript::accessible_lines(&[
            Entry::notice("cancelling the turn"),
        ])));
    } else {
        input.put_back(line);
    }
    true
}

/// Sets aside what was typed before a question is shown, so that none of it
/// answers the question. Returns false when that included `/cancel`.
fn set_typed_aside(host: &SessionHost, input: &mut dyn InputSource) -> bool {
    /// How long a line that was typed can take to be read.
    const READ_WAIT: std::time::Duration = std::time::Duration::from_millis(100);
    while take_typed(host, input, READ_WAIT) {}
    !host.cancellation.is_cancelled()
}

/// The questions put to the user, one after the other.
fn questions_line(questions: &[Question]) -> String {
    let texts: Vec<&str> = questions
        .iter()
        .map(|question| question.text.as_str())
        .collect();
    texts.join(" ")
}

fn collect_accessible_questions(
    questions: &[Question],
    host: &SessionHost,
    input: &mut dyn InputSource,
) -> Result<Answer> {
    let mut answers = Vec::new();
    for question in questions {
        if !answers.is_empty() && !set_typed_aside(host, input) {
            return Ok(Answer::Cancelled);
        }
        let mut lines = vec![format!("Question: {}", question.text)];
        for (index, option) in question.options.iter().enumerate() {
            lines.push(format!(
                "Option {}: {}",
                index.saturating_add(1),
                option.label
            ));
            if let Some(description) = &option.description {
                lines.push(format!("Description: {description}"));
            }
        }
        lines.push("Answer: enter an option number, or /cancel".to_owned());
        host.show(&transcript::append_lines(&lines));
        loop {
            let Some(line) = input.next_answer()? else {
                host.interrupt();
                return Ok(Answer::Cancelled);
            };
            if line.trim() == "/cancel" {
                host.interrupt();
                return Ok(Answer::Cancelled);
            }
            if let Some(choice) = line
                .trim()
                .parse::<usize>()
                .ok()
                .and_then(|number| number.checked_sub(1))
                .filter(|index| *index < question.options.len())
            {
                answers.push(choice);
                break;
            }
            host.show(b"Answer: invalid option number; try again or /cancel\n");
        }
    }
    Ok(Answer::Chosen(answers))
}

/// Runs one turn while keeping the keyboard live.
///
/// The turn runs on its own thread because a turn that ran here would block
/// every keystroke until the model finished. What the user types meanwhile is
/// submitted to the steering queue, which the turn drains at the boundaries it
/// already computes; Escape and Control-C reach the cancellation flag the turn
/// already checks.
///
/// Returns the turn's outcome. Cancellation is reported by the turn itself
/// rather than by abandoning it, so the conversation keeps whatever the turn
/// had already recorded.
fn run_turn_steerable(
    history: &mut History,
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
    gesture: &mut rune_term::shell::EscapeGesture,
    commands: &TurnCommands<'_>,
) -> Steered<turn::TurnOutcome> {
    run_steerable(history, host, reader, gesture, Some(commands), |taken| {
        host.run_turn(taken)
            .and_then(turn::TurnOutcome::into_strict)
    })
}

/// Tool calls in one turn after which the transcript hint appears.
const TRANSCRIPT_HINT_CALLS: usize = 3;

/// Returns true when a prompt names a path or a file, such as `src/x` or
/// `notes.md`, without an `@` mention.
fn names_a_file_without_a_mention(text: &str) -> bool {
    if text.contains('@') {
        return false;
    }
    text.split_whitespace().any(|token| {
        let token = token
            .trim_matches(|ch: char| matches!(ch, ',' | ';' | ':' | '(' | ')' | '"' | '\'' | '`'));
        token.contains('/')
            || token.rsplit_once('.').is_some_and(|(stem, extension)| {
                !stem.is_empty()
                    && (1..=6).contains(&extension.len())
                    && extension.chars().all(|ch| ch.is_ascii_alphanumeric())
                    && extension.chars().any(|ch| ch.is_ascii_alphabetic())
            })
    })
}

/// How long a turn runs before the queue hint appears.
const QUEUE_HINT_AFTER: std::time::Duration = std::time::Duration::from_secs(5);

/// Slash commands that run while a turn is in flight. They read or change
/// session settings and never touch the conversation the turn is using.
const TURN_SAFE_COMMANDS: &[&str] = &[
    "status",
    "cost",
    "context",
    "help",
    "tasks",
    "diff",
    "copy",
    "permissions",
    "effort",
    "network",
    "statusline",
    "theme",
    "btw",
];

/// What a slash command typed during a turn does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TurnCommandKind {
    /// Runs now.
    Run,
    /// Waits for the turn to end; the draft is kept.
    Later,
    /// Not a command name, so the text is steering.
    Steer,
}

/// Classifies a command name typed during a turn. `custom` says whether a
/// discovered command has the name.
fn turn_command_kind(name: &str, custom: bool) -> TurnCommandKind {
    let builtin = rune_term::commands::find(name).is_some();
    if builtin && TURN_SAFE_COMMANDS.contains(&name) {
        TurnCommandKind::Run
    } else if builtin || custom {
        TurnCommandKind::Later
    } else {
        TurnCommandKind::Steer
    }
}

/// What a slash command needs while a turn holds the conversation.
struct TurnCommands<'a> {
    /// The discovered custom commands.
    commands: &'a rune_context::commands::Discovery,
    /// The provider name as configured.
    provider: &'a str,
    /// The endpoint requests go to.
    endpoint: &'a str,
    /// The workspace the session runs in.
    workspace: &'a Utf8Path,
    /// Where themes and settings are saved.
    paths: &'a Paths,
}

/// The notice for a command that has to wait for the turn to end.
fn turn_command_later(name: &str) -> String {
    format!("/{name} is available when the turn has finished")
}

/// The notice for a /quit queued behind the running turn.
fn turn_quit_queued() -> String {
    String::from("the session ends when this turn finishes; ctrl-c stops the turn now")
}

/// Runs a turn-safe command while a turn is in flight and returns the lines to
/// commit. Commands that need the conversation say they have to wait.
fn turn_command(
    host: &SessionHost,
    context: &TurnCommands<'_>,
    name: &str,
    arguments: &str,
) -> Vec<String> {
    host.absorb_helper_usage();
    let info = host.info(context.provider, context.endpoint);
    let mut captured: Vec<u8> = Vec::new();
    let handled = match handle_command(
        name,
        arguments,
        context.commands,
        None,
        context.workspace,
        &info,
        &mut captured,
    ) {
        Ok(handled) => handled,
        Err(err) => return vec![error_note(&err)],
    };
    let mut lines = output_lines(&captured);
    let note =
        match handled {
            Handled::Continue => None,
            Handled::Effort(requested) => {
                let reply = set_effort(host, requested.as_deref());
                Some(
                    if requested.is_some() && reply.starts_with("effort set to") {
                        format!("{reply}; applies from the next request")
                    } else {
                        reply
                    },
                )
            }
            Handled::Permissions(requested) => Some(set_permissions(host, requested.as_deref())),
            Handled::Network(requested) => Some(set_network(host, requested.as_deref())),
            Handled::StatusLine(requested) => Some(set_statusline(host, requested.as_deref())),
            Handled::Theme(Some(theme)) => Some(set_theme_named(host, context.paths, &theme)),
            Handled::Theme(None) => Some(format!(
                "themes: {}; /theme <name> switches",
                theme_names(context.paths).join(", ")
            )),
            Handled::Tasks => {
                lines.extend(task_list(host));
                None
            }
            Handled::Aside(None) => Some(aside::USAGE.to_owned()),
            Handled::Aside(Some(question)) => Some(match aside::prepare(host, None, &question) {
                Ok(asked) => {
                    asked.send(&host.asides);
                    aside::ASKING.to_owned()
                }
                Err(err) => error_note(&err),
            }),
            Handled::Copy(_) if host.accessible => {
                Some("accessible mode: copy the reply from terminal scrollback".to_owned())
            }
            // The conversation belongs to the running turn, so `all` waits.
            Handled::Copy(arguments) if arguments == "all" => Some(turn_command_later("copy all")),
            Handled::Copy(arguments) => Some(copy_command(
                host,
                &arguments,
                turn_reply(host),
                no_conversation,
            )),
            Handled::Diff(path) => match diff_entries(host, path.as_deref()) {
                Ok(entries) => {
                    lines.extend(entries.into_iter().flat_map(|entry| {
                        entry.text.lines().map(str::to_owned).collect::<Vec<_>>()
                    }));
                    None
                }
                Err(line) => Some(line),
            },
            _ => Some(turn_command_later(name)),
        };
    lines.extend(note);
    lines
}

/// Returns the reply `/copy` takes during a turn: the newest committed
/// answer, or the answer being written when this turn has produced text.
fn turn_reply(host: &SessionHost) -> Option<String> {
    let partial = host.partial_answer();
    if !partial.trim().is_empty() {
        return Some(partial);
    }
    lock_value(&host.transcript)
        .iter()
        .rev()
        .find(|entry| entry.speaker == transcript::Speaker::Assistant)
        .map(|entry| entry.text.clone())
        .filter(|text| !text.trim().is_empty())
}

/// Runs `work` on its own thread while the keyboard stays live, with the
/// same steering, cancellation and approval handling as a turn.
fn run_steerable<T: Send>(
    history: &mut History,
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
    gesture: &mut rune_term::shell::EscapeGesture,
    commands: Option<&TurnCommands<'_>>,
    work: impl FnOnce(&mut History) -> Result<T> + Send,
) -> Steered<T> {
    host.clear_finished_agents();
    if !reader.is_active() {
        // Without a terminal there are no keys to read, so the work runs here
        // and the steering path is simply unused.
        return Steered::alone(work(history), None);
    }

    // Cleared before the turn rather than after, so a cancel that arrived as
    // the previous turn ended cannot stop this one before it starts.
    host.cancellation.reset();
    host.fresh_turn_context();
    // The host's copy of the typed line is what every streamed frame draws, so
    // it starts from the reader's line rather than whatever the last turn left.
    if let Ok(mut typed) = host.typed.lock() {
        *typed = (reader.line().to_owned(), reader.column());
    }
    let mut submitted: Vec<String> = Vec::new();
    let mut lanes: Vec<Lane> = Vec::new();

    let (requests, pending) = mpsc::channel();
    if let Ok(mut slot) = host.approval_requests.lock() {
        *slot = Some(requests);
    }
    let (questions, pending_questions) = mpsc::channel();
    if let Ok(mut slot) = host.questions.requests.lock() {
        *slot = Some(questions);
    }

    host.arm_escape_hint(false);
    // Set when the work returns, however it returns, so a menu opened over
    // the turn closes with it.
    let finished = std::sync::atomic::AtomicBool::new(false);
    let tracked = |taken: &mut History| {
        let _finished = SetOnDrop(&finished);
        work(taken)
    };
    // An approval that arrived while the subagent menu was open, answered as
    // soon as the menu closes.
    let mut stashed: Option<ApprovalRequest> = None;
    let (result, diagnostic) = run_on_worker(history, tracked, || {
        // A cancellation raised elsewhere, such as by a signal, reaches the
        // running tool within one poll.
        if host.cancellation.is_cancelled() {
            host.turn_context_cancel();
        }
        if !gesture.is_armed() {
            host.arm_escape_hint(false);
        }
        if let Some(request) = stashed.take().or_else(|| pending.try_recv().ok()) {
            gesture.disarm();
            host.arm_escape_hint(false);
            let answer = collect_approval(&request, host, reader);
            if answer.outcome == ApprovalOutcome::Deny && !host.cancellation.is_cancelled() {
                let dim = host.theme().sgr(Slot::Dim, host.depth);
                host.commit_lines(&[styled(&dim, &denial_row(answer.message.as_deref()))]);
            }
            let _ = request.answer.send(answer);
            host.draw_stream_with(reader.line(), reader.column());
            return;
        }
        if let Ok(request) = pending_questions.try_recv() {
            gesture.disarm();
            host.arm_escape_hint(false);
            let _asking = host.asking(&questions_line(&request.questions));
            let answer = collect_questions(&request.questions, host, reader);
            let _ = request.answer.send(answer);
            host.draw_stream_with(reader.line(), reader.column());
            return;
        }
        sync_layout(reader, host, &prompt_marker(host));
        reader.set_context(rune_term::keys::Context::Turn);
        let polled = reader.poll_key(rune_term::shell::POLL_INTERVAL);
        reader.set_context(rune_term::keys::Context::Menu);
        let Some(key) = polled else {
            if host.show_asides() {
                host.draw_stream_with(reader.line(), reader.column());
            }
            host.flush_frame();
            host.tick();
            if host.turn_elapsed() >= QUEUE_HINT_AFTER {
                host.offer_hint(crate::hints::Hint::Queue);
            }
            return;
        };
        match key {
            KeyAction::ExternalEditor => {
                gesture.disarm();
                edit_draft(reader, host);
                host.draw_stream_with(reader.line(), reader.column());
            }
            KeyAction::Transcript => {
                gesture.disarm();
                let _ = view_transcript(reader, host);
                host.draw_stream_with(reader.line(), reader.column());
            }
            // Enter submits what has been typed as steering rather than as
            // a new turn, so a correction reaches the running turn instead
            // of queueing behind it.
            KeyAction::Submit => {
                let text = lane_text(reader);
                gesture.disarm();
                // A command name runs now or waits for the turn; anything
                // else, such as a path written with a leading slash, steers.
                if let Some(context) = commands
                    && let Input::Command { name, arguments } = Input::parse(text.trim())
                {
                    let custom = context
                        .commands
                        .commands
                        .iter()
                        .any(|command| command.name == name);
                    match turn_command_kind(&name, custom) {
                        TurnCommandKind::Run if name == "diff" => {
                            reader.clear();
                            let path = (!arguments.trim().is_empty()).then(|| arguments.trim());
                            match diff_entries(host, path) {
                                Ok(entries) => {
                                    let _ = view_text(reader, host, entries);
                                    host.draw_stream_with("", 0);
                                }
                                Err(line) => host.draw_notice_with(&line, "", 0),
                            }
                            return;
                        }
                        TurnCommandKind::Run => {
                            reader.clear();
                            let mut lines = turn_command(host, context, &name, &arguments);
                            if name == "help" {
                                lines.push(String::new());
                                lines.extend(
                                    rune_term::input::render_bindings_help(true, reader.keymap())
                                        .lines()
                                        .map(str::to_owned),
                                );
                            }
                            host.commit_lines(&lines);
                            host.draw_stream_with("", 0);
                            return;
                        }
                        // Leaving waits for the turn and then happens by
                        // itself: a /quit typed as an answer finishes would
                        // otherwise sit in the draft until a second Enter.
                        TurnCommandKind::Later if matches!(name.as_str(), "quit" | "exit") => {
                            lock_value(&host.queued).push_back(text.into());
                            lanes.push(Lane::Queue);
                            reader.clear();
                            host.draw_notice_with(&turn_quit_queued(), "", 0);
                            return;
                        }
                        TurnCommandKind::Later => {
                            host.draw_notice_with(
                                &turn_command_later(&name),
                                reader.line(),
                                reader.column(),
                            );
                            return;
                        }
                        TurnCommandKind::Steer => {}
                    }
                }
                let message = Queued::of(reader, text.clone());
                reader.clear();
                if text.is_empty() {
                    host.draw_stream_with("", 0);
                    return;
                }
                // A correction is words alone, so this waits for its own turn.
                if !message.images.is_empty() {
                    lock_value(&host.queued).push_back(message);
                    lanes.push(Lane::Queue);
                    host.draw_notice_with(IMAGE_WAITS, "", 0);
                    return;
                }
                let notice = match host.steering.submit(text.clone()) {
                    Ok(()) => {
                        lock_value(&host.pending_steer).push(text.clone());
                        lanes.push(Lane::Steer);
                        submitted.push(text);
                        String::from("steering queued for the next boundary")
                    }
                    Err(err) => err.message().to_owned(),
                };
                // Drawn with the emptied line, so the submitted text does
                // not stay on screen as though it were still being typed.
                host.draw_notice_with(&notice, "", 0);
            }
            // Escape over an empty draft interrupts at once. Over a typed
            // correction it keeps the text and waits for a second press, so a
            // stray Escape does not stop the work being steered.
            KeyAction::Escape => {
                if reader.line().is_empty() || gesture.record() {
                    gesture.disarm();
                    host.arm_escape_hint(false);
                    host.interrupt();
                    host.draw_notice_with("interrupting", reader.line(), reader.column());
                } else {
                    host.arm_escape_hint(true);
                    host.draw_stream_with(reader.line(), reader.column());
                }
            }
            // Control-C clears a typed correction first, keeping it for Up,
            // then interrupts. The session is left from the prompt the
            // interrupted turn returns to, so a press here never abandons a
            // turn still writing.
            KeyAction::Cancel => {
                gesture.disarm();
                if reader.line().is_empty() {
                    host.interrupt();
                    host.draw_notice("interrupting");
                } else {
                    host.save_cleared(&reader.expanded_line());
                    reader.clear();
                    host.draw_stream_with("", 0);
                }
            }
            KeyAction::Suspend => {
                gesture.disarm();
                rune_term::modes::suspend();
            }
            KeyAction::CycleReasoning => {
                gesture.disarm();
                host.cycle_reasoning();
            }
            // Tab holds the draft as a new turn that starts once this one
            // ends.
            KeyAction::Queue => {
                gesture.disarm();
                host.hint_used(crate::hints::Hint::Queue);
                let text = lane_text(reader);
                if text.is_empty() {
                    return;
                }
                lock_value(&host.queued).push_back(Queued::of(reader, text));
                lanes.push(Lane::Queue);
                reader.clear();
                host.draw_stream_with("", 0);
            }
            // The newest message still waiting comes back for editing; a
            // steering message the turn already took in is skipped.
            KeyAction::PullQueued => {
                gesture.disarm();
                let mut recovered: Option<Queued> = None;
                while recovered.is_none() {
                    let Some(lane) = lanes.pop() else {
                        break;
                    };
                    recovered = match lane {
                        Lane::Queue => lock_value(&host.queued).pop_back(),
                        Lane::Steer => host.steering.take_newest().map(|text| {
                            lock_value(&host.pending_steer).pop();
                            submitted.pop();
                            text.into()
                        }),
                    };
                }
                let Some(message) = recovered else {
                    return;
                };
                let typed = Queued::of(reader, reader.expanded_line());
                put_in_draft(reader, &[typed, message]);
                host.draw_stream_with(reader.line(), reader.column());
            }
            KeyAction::TogglePlan => {
                host.toggle_plan();
                host.draw_stream_with(reader.line(), reader.column());
            }
            // The menu gives way to an approval, which is answered first,
            // and to the end of the turn.
            KeyAction::Agents => {
                gesture.disarm();
                host.arm_escape_hint(false);
                choose_agent(host, reader, &mut || {
                    if stashed.is_none() {
                        stashed = pending.try_recv().ok();
                    }
                    stashed.is_some() || finished.load(std::sync::atomic::Ordering::Relaxed)
                });
                host.draw_stream_with(reader.line(), reader.column());
            }
            // The mode, effort and model change only at the idle prompt.
            KeyAction::ModeCycle | KeyAction::EffortCycle | KeyAction::ModelCycle => {}
            // Anything else is an edit, so a half-finished cancel gesture
            // is abandoned rather than left armed, and the line is redrawn
            // with the text that has been typed so far.
            _ => {
                gesture.disarm();
                // The reader's line is passed rather than read back from
                // the host, so the keystroke that just landed is drawn and
                // not the state before it.
                host.draw_stream_with(reader.line(), reader.column());
            }
        }
    });
    host.arm_escape_hint(false);
    if let Ok(mut slot) = host.approval_requests.lock() {
        *slot = None;
    }
    if let Ok(mut slot) = host.questions.requests.lock() {
        *slot = None;
    }
    // Anything still queued was typed after the turn's last boundary, so the
    // turn never saw it. The queue is drained in one piece, which makes what is
    // left the newest submissions and everything before them what was applied.
    let unsent: Vec<String> = host
        .steering
        .drain(rune_agent::Boundary::Finalizing)
        .into_iter()
        .map(|message| message.text)
        .collect();
    lock_value(&host.pending_steer).clear();
    let applied_count = submitted.len().saturating_sub(unsent.len());
    submitted.truncate(applied_count);
    let mut steered = Steered::alone(result, diagnostic);
    steered.interrupted |= host.cancellation.is_cancelled();
    steered.failed &= !steered.interrupted;
    steered.applied = submitted;
    steered.unsent = unsent;
    steered
}

/// Sets a flag when dropped.
struct SetOnDrop<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for SetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// What the subagent menu says when the turn has started none.
const NO_AGENTS: &str = "no subagents have run in this turn";

/// The subagent menu's title.
const AGENTS_TITLE: &str = "subagents";

/// The subagent menu's keys, shown in the hint row.
const AGENTS_HINT: &str = "enter view   k stop   s steer   esc close";

/// Keeps streamed frames and committed rows off the screen while a menu is
/// drawn over a running turn; rows committed meanwhile reach scrollback once
/// it is dropped.
struct ScreenHold<'a>(&'a SessionHost);

impl<'a> ScreenHold<'a> {
    fn take(host: &'a SessionHost) -> Self {
        let _frame = host
            .screen
            .frame
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        host.screen
            .transcript_open
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Self(host)
    }

    /// Takes the screen again after something that releases it on its own,
    /// such as the transcript viewer.
    fn retake(&self) {
        let _frame = self
            .0
            .screen
            .frame
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.0
            .screen
            .transcript_open
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

impl Drop for ScreenHold<'_> {
    fn drop(&mut self) {
        {
            let _frame = self
                .0
                .screen
                .frame
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.0
                .screen
                .transcript_open
                .store(false, std::sync::atomic::Ordering::Relaxed);
        }
        self.0.release_withheld();
    }
}

/// The subagent menu over a running turn: each child's name, state, time,
/// tokens and task, kept current while it is open. Enter shows the chosen
/// child's transcript, `k` stops it and `s` sends it one line of steering.
///
/// Returns when the user closes it or `give_way` says something else needs
/// the screen, such as an approval or the end of the turn.
fn choose_agent(
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
    give_way: &mut dyn FnMut() -> bool,
) {
    use rune_term::input::ChoiceKey;

    let Some(board) = host.agent_board().map(Arc::clone) else {
        host.draw_notice_with(NO_AGENTS, reader.line(), reader.column());
        return;
    };
    if board.is_empty() {
        host.draw_notice_with(NO_AGENTS, reader.line(), reader.column());
        return;
    }
    let hold = ScreenHold::take(host);
    reader.set_context(rune_term::keys::Context::Menu);
    reader.discard_pending();
    let mut cursor = 0_usize;
    let mut said: Option<String> = None;
    let mut paced = false;
    loop {
        if host.cancellation.is_cancelled() || give_way() {
            break;
        }
        let rows = board.rows();
        let Some(last) = rows.len().checked_sub(1) else {
            break;
        };
        cursor = cursor.min(last);
        let Some(chosen) = rows.get(cursor) else {
            break;
        };
        let menu = agent_menu(host, &rows, cursor, said.as_deref());
        *lock_value(&host.approval_hint) = Some(AGENTS_HINT);
        if draw_choice(host, AGENTS_TITLE, &menu, &[], paced).is_err() {
            break;
        }
        let key = reader.poll_choice_key(rune_term::shell::POLL_INTERVAL);
        paced = key.is_none();
        let Some(key) = key else {
            continue;
        };
        said = None;
        match key {
            ChoiceKey::Action(KeyAction::Up) => cursor = cursor.saturating_sub(1),
            ChoiceKey::Action(KeyAction::Down) => cursor = cursor.saturating_add(1).min(last),
            ChoiceKey::Action(KeyAction::Submit) => {
                let _ = view_agent(reader, host, &board, chosen.seq);
                hold.retake();
                reader.set_context(rune_term::keys::Context::Menu);
            }
            ChoiceKey::Char('k') => {
                said = Some(if board.stop(chosen.seq) {
                    format!("stopping {}", chosen.name)
                } else {
                    format!("{} already ended", chosen.name)
                });
            }
            ChoiceKey::Char('s') if chosen.state.is_live() => {
                let title = format!(
                    "steer {}: one line, enter sends, esc goes back",
                    chosen.name
                );
                said = read_line_field(host, reader, &title).map(|text| {
                    match board.steer(chosen.seq, &text) {
                        Ok(()) => format!("steering queued for {}", chosen.name),
                        Err(err) => err.message().to_owned(),
                    }
                });
                reader.set_context(rune_term::keys::Context::Menu);
            }
            ChoiceKey::Char('s') => said = Some(format!("{} already ended", chosen.name)),
            ChoiceKey::Char('q')
            | ChoiceKey::Action(
                KeyAction::Escape | KeyAction::Cancel | KeyAction::Interrupt | KeyAction::Agents,
            ) => break,
            ChoiceKey::Action(KeyAction::Suspend) => rune_term::modes::suspend(),
            ChoiceKey::Char(_) | ChoiceKey::Bound(_) | ChoiceKey::Action(_) => {}
        }
    }
    lock_value(&host.approval_hint).take();
    drop(hold);
}

/// The subagent menu's rows: one per child, the chosen one marked, and a
/// line saying what the last key did.
fn agent_menu(
    host: &SessionHost,
    rows: &[crate::agent_board::AgentRow],
    cursor: usize,
    said: Option<&str>,
) -> Vec<String> {
    let width = usize::from(host.width()).saturating_sub(2);
    let items: Vec<String> = rows.iter().map(|row| row.text(width)).collect();
    let mut picker =
        rune_term::picker::Picker::new(AGENTS_TITLE, items, rune_term::picker::DEFAULT_WINDOW);
    let room = host.menu_room().saturating_sub(1).max(1);
    picker.set_window(menu_window(
        rows.len(),
        rune_term::picker::DEFAULT_WINDOW,
        room,
    ));
    picker.to(cursor);
    let mut menu = picker.rows(&host.theme(), host.depth);
    menu.truncate(room);
    if let Some(said) = said {
        let dim = host.theme().sgr(Slot::Dim, host.depth);
        menu.push(styled(&dim, &transcript::sanitize(said)));
    }
    menu
}

/// Reads one line in a field under the menu. Returns `None` when the user
/// goes back or the turn is cancelled.
fn read_line_field(
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
    title: &str,
) -> Option<String> {
    let previous = lock_value(&host.approval_hint).replace(COMMENT_HINT);
    reader.set_context(rune_term::keys::Context::Editor);
    let line = reader.with_temporary_line(|field| {
        loop {
            if host.cancellation.is_cancelled() {
                return None;
            }
            let (rows, caret) = transcript::render_draft_at(
                rune_term::shell::prompt(),
                field.line(),
                field.column(),
                usize::from(host.width()),
            );
            if draw_field(host, title, &rows, caret).is_err() {
                return None;
            }
            match field.poll_key(rune_term::shell::POLL_INTERVAL) {
                Some(KeyAction::Submit) => {
                    let text = field.line().trim().to_owned();
                    if !text.is_empty() {
                        return Some(text);
                    }
                }
                Some(KeyAction::Escape | KeyAction::Cancel | KeyAction::Interrupt) => return None,
                Some(KeyAction::Suspend) => rune_term::modes::suspend(),
                Some(_) | None => {}
            }
        }
    });
    *lock_value(&host.approval_hint) = previous;
    line
}

/// Asks for a decision, with the window title saying the user is needed.
fn collect_approval(
    request: &ApprovalRequest,
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
) -> ApprovalAnswer {
    host.set_title_state("waiting for you");
    host.set_progress(4);
    host.notify_unfocused(
        reader.focus(),
        host.turn_elapsed(),
        &format!("waiting for approval: {}", request.tool),
    );
    let answer = collect_approval_inner(request, host, reader);
    reader.set_context(rune_term::keys::Context::Menu);
    lock_value(&host.approval_hint).take();
    host.set_title_state("working");
    host.set_progress(3);
    answer
}

/// How long a new approval or question ignores keys, so keys typed for
/// something else cannot answer it.
const APPROVAL_QUARANTINE: std::time::Duration = std::time::Duration::from_millis(300);

/// The one-key approval menu: the rows offered and the highlight, which is
/// shown only once an arrow was pressed.
#[derive(Clone, Debug)]
struct ApprovalMenu {
    /// Action id, text and outcome of each row, top first.
    rows: Vec<(&'static str, &'static str, ApprovalOutcome)>,
    /// The highlighted row, once an arrow was pressed.
    highlight: Option<usize>,
    /// Whether running the action needs Enter after `y`: a command that
    /// changes things beyond undoing, such as a deletion or a push.
    confirm: bool,
}

impl ApprovalMenu {
    /// The rows a request offers.
    fn for_request(request: &ApprovalRequest) -> Self {
        let mut rows = vec![("approve_once", "run once", ApprovalOutcome::RunOnce)];
        if request.rememberable {
            rows.push((
                "approve_session",
                "allow for this session",
                ApprovalOutcome::RememberForSession,
            ));
        }
        if request.project_pattern.is_some() {
            rows.push((
                "approve_always",
                "always allow in this project",
                ApprovalOutcome::AlwaysForProject,
            ));
        }
        rows.push(("deny", "deny", ApprovalOutcome::Deny));
        rows.push((
            "deny_with_message",
            "deny and say what to do instead",
            ApprovalOutcome::Deny,
        ));
        Self {
            rows,
            highlight: None,
            confirm: !request.rememberable && names_command(&request.tool),
        }
    }

    /// The row the highlight starts on.
    fn deny_row(&self) -> usize {
        self.rows
            .iter()
            .position(|(id, _, _)| *id == "deny")
            .unwrap_or_default()
    }

    /// The outcome of an action, when its row is offered.
    fn by_id(&self, id: &str) -> Option<ApprovalOutcome> {
        self.rows
            .iter()
            .find(|(shown, _, _)| *shown == id)
            .map(|(_, _, outcome)| *outcome)
    }

    /// The hint row's text.
    fn hint(&self) -> &'static str {
        if self.confirm {
            "y then enter runs it   n deny   tab comment"
        } else if self.by_id("approve_session").is_some() {
            "y once   a session   n deny   tab comment"
        } else {
            "y once   n deny   tab comment"
        }
    }

    /// The menu rows, each led by the first key bound to it, the highlighted
    /// one marked.
    fn lines(
        &self,
        theme: &Theme,
        depth: ColorDepth,
        keymap: &rune_term::keys::Keymap,
    ) -> Vec<String> {
        let accent = theme.sgr(Slot::Accent, depth);
        self.rows
            .iter()
            .enumerate()
            .map(|(index, (id, text, _))| {
                let key = keymap.keys(id).into_iter().next().unwrap_or_default();
                if self.highlight == Some(index) {
                    styled(&accent, &format!("> {key}  {text}"))
                } else {
                    format!("  {key}  {text}")
                }
            })
            .collect()
    }
}

/// What a key does to an approval.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ApprovalStep {
    /// Nothing yet.
    Stay,
    /// The answer.
    Answer(ApprovalOutcome),
    /// A denial that also interrupts the turn.
    Interrupt,
    /// Open the field for what to do instead.
    Comment,
    /// Suspend the session.
    Suspend,
}

/// Maps one key to its effect: the approval actions (`y`, `a`, `p`, `n` or
/// Escape, and Tab by default) answer, Control-C and Control-D deny and
/// interrupt, the arrows move a highlight that Enter confirms, and every
/// other key does nothing.
fn approval_key(key: rune_term::input::ChoiceKey, menu: &mut ApprovalMenu) -> ApprovalStep {
    use rune_term::input::ChoiceKey;
    match key {
        ChoiceKey::Bound("deny_with_message") => ApprovalStep::Comment,
        ChoiceKey::Bound(id) => menu
            .by_id(id)
            .map_or(ApprovalStep::Stay, ApprovalStep::Answer),
        ChoiceKey::Char(_) => ApprovalStep::Stay,
        ChoiceKey::Action(KeyAction::Cancel | KeyAction::Interrupt) => ApprovalStep::Interrupt,
        ChoiceKey::Action(KeyAction::Suspend) => ApprovalStep::Suspend,
        ChoiceKey::Action(arrow @ (KeyAction::Up | KeyAction::Down)) => {
            let last = menu.rows.len().saturating_sub(1);
            menu.highlight = Some(match (menu.highlight, arrow) {
                (None, _) => menu.deny_row(),
                (Some(row), KeyAction::Up) => row.saturating_sub(1),
                (Some(row), _) => row.saturating_add(1).min(last),
            });
            ApprovalStep::Stay
        }
        ChoiceKey::Action(KeyAction::Submit) => menu
            .highlight
            .and_then(|row| menu.rows.get(row))
            .map_or(ApprovalStep::Stay, |(id, _, outcome)| {
                if *id == "deny_with_message" {
                    ApprovalStep::Comment
                } else {
                    ApprovalStep::Answer(*outcome)
                }
            }),
        ChoiceKey::Action(_) => ApprovalStep::Stay,
    }
}

/// The hint row while an action that cannot be remembered waits for Enter.
const CONFIRM_HINT: &str = "enter runs it   n deny";

/// What a key means for an action whose approval cannot be remembered, such
/// as one that destroys data: `y` (or Enter on the highlighted row) arms it,
/// and only a following Enter runs it. A repeated `y` does nothing, so a held
/// key never approves; any other key acts as usual and disarms.
fn confirmed_key(
    armed: &mut bool,
    key: rune_term::input::ChoiceKey,
    menu: &mut ApprovalMenu,
) -> ApprovalStep {
    use rune_term::input::ChoiceKey;
    if *armed {
        match key {
            ChoiceKey::Action(KeyAction::Submit) => {
                return ApprovalStep::Answer(ApprovalOutcome::RunOnce);
            }
            ChoiceKey::Bound("approve_once") => return ApprovalStep::Stay,
            _ => *armed = false,
        }
    }
    match approval_key(key, menu) {
        ApprovalStep::Answer(ApprovalOutcome::RunOnce) => {
            *armed = true;
            ApprovalStep::Stay
        }
        other => other,
    }
}

/// The activity line while a denial's message is typed.
const COMMENT_TITLE: &str = "tell the model what to do instead (enter sends, esc goes back)";

/// The hint row while a denial's message is typed.
const COMMENT_HINT: &str = "enter send   esc back";

/// How the message field for a denial ended.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Comment {
    /// The message to send with the denial.
    Sent(String),
    /// Back to the approval menu.
    Back,
    /// Deny and interrupt the turn.
    Interrupt,
}

/// Edits a one-line message for a denial in a composer of its own, so the
/// draft being written for the turn is left as it was.
fn approval_comment(host: &SessionHost, reader: &mut rune_term::input::KeyReader) -> Comment {
    // The field is edited like a draft, so the approval keys do not apply.
    reader.set_context(rune_term::keys::Context::Editor);
    let comment = reader.with_temporary_line(|field| {
        loop {
            if host.cancellation.is_cancelled() {
                return Comment::Interrupt;
            }
            let (rows, caret) = transcript::render_draft_at(
                rune_term::shell::prompt(),
                field.line(),
                field.column(),
                usize::from(host.width()),
            );
            if draw_field(host, COMMENT_TITLE, &rows, caret).is_err() {
                return Comment::Back;
            }
            match field.poll_key(rune_term::shell::POLL_INTERVAL) {
                Some(KeyAction::Submit) => {
                    let text = field.line().trim().to_owned();
                    if !text.is_empty() {
                        return Comment::Sent(text);
                    }
                }
                Some(KeyAction::Escape) => return Comment::Back,
                Some(KeyAction::Cancel | KeyAction::Interrupt) => return Comment::Interrupt,
                Some(KeyAction::Suspend) => rune_term::modes::suspend(),
                Some(_) | None => {}
            }
        }
    });
    reader.set_context(rune_term::keys::Context::Approval);
    comment
}

/// Draws a one-line field under an activity line, like [`draw_choice`].
fn draw_field(host: &SessionHost, title: &str, rows: &[String], caret: (u16, u16)) -> Result<()> {
    let _frame = host
        .screen
        .frame
        .lock()
        .map_err(|_| RuneError::new(ErrorCode::Internal, "the frame lock was poisoned"))?;
    let out = host
        .screen
        .live_out
        .lock()
        .ok()
        .and_then(|slot| slot.clone())
        .ok_or_else(|| RuneError::new(ErrorCode::InputRequired, "choice output is unavailable"))?;
    let painted = host.paint_in(
        Some(UiState::Approval),
        &[],
        Some(title),
        rows,
        &[],
        &[],
        caret,
        true,
    )?;
    if painted.is_empty() {
        return Ok(());
    }
    let mut sink = LockedSink { stream: out };
    sink.write_all(&painted)?;
    sink.flush()?;
    Ok(())
}

/// What the model is told an approval denial was about.
fn denied_action(tool: &str) -> &'static str {
    if tool == "shell" {
        "command"
    } else if FILE_TOOLS.contains(&tool) {
        "change"
    } else {
        "call"
    }
}

/// The reason a denial reports to the model, with what the user said.
fn denial_reason(reason: &str, tool: &str, message: Option<&str>) -> String {
    let action = denied_action(tool);
    match message {
        Some(message) => {
            format!("{reason}; the user denied this {action} and said: {message}")
        }
        None => format!("{reason}; the user denied this {action}"),
    }
}

/// The row committed after a denial: what the user said, or that it was denied.
fn denial_row(message: Option<&str>) -> String {
    message.map_or_else(
        || "denied".to_owned(),
        |message| format!("denied: {message}"),
    )
}

/// A saved rule as the user is shown it: `allow shell "cargo test *" in /w`.
fn project_rule_text(tool: &str, pattern: &str, workspace: &Utf8Path) -> String {
    format!("allow {tool} \"{pattern}\" in {workspace}")
}

/// The question asked before a rule is saved.
const SAVE_RULE_QUESTION: &str = "save this rule to your user configuration?";

/// The rows under the save question: the rule, then the two answers.
fn save_rule_rows(rule: &str) -> Vec<String> {
    vec![
        format!("  {rule}"),
        String::new(),
        "  y  yes".to_owned(),
        "  n  no".to_owned(),
    ]
}

/// Shows the rule an "always allow" answer would save and asks before saving
/// it. Returns true for yes; no and Escape go back to the approval menu.
fn confirm_rule(host: &SessionHost, reader: &mut rune_term::input::KeyReader, rule: &str) -> bool {
    use rune_term::input::ChoiceKey;
    *lock_value(&host.approval_hint) = Some("y yes   n no");
    // A yes or no question, so the approval keys do not apply.
    reader.set_context(rune_term::keys::Context::Menu);
    let rows = save_rule_rows(rule);
    let mut paced = false;
    let saved = loop {
        if host.cancellation.is_cancelled()
            || draw_choice(host, SAVE_RULE_QUESTION, &rows, &[], paced).is_err()
        {
            break false;
        }
        paced = true;
        match reader.poll_choice_key(rune_term::shell::POLL_INTERVAL) {
            Some(ChoiceKey::Char('y')) => break true,
            Some(ChoiceKey::Char('n') | ChoiceKey::Action(KeyAction::Escape)) => break false,
            Some(ChoiceKey::Action(KeyAction::Cancel | KeyAction::Interrupt)) => {
                host.interrupt();
                break false;
            }
            _ => {}
        }
    };
    reader.set_context(rune_term::keys::Context::Approval);
    saved
}

/// Shows the complete request in scrollback, then waits for a one-key answer.
///
/// Keys already waiting are dropped and keys in the first moments after the
/// request appears are ignored, so type-ahead never approves anything.
fn collect_approval_inner(
    request: &ApprovalRequest,
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
) -> ApprovalAnswer {
    let mut menu = ApprovalMenu::for_request(request);
    *lock_value(&host.approval_hint) = Some(menu.hint());
    reader.set_context(rune_term::keys::Context::Approval);
    reader.discard_pending();
    host.refresh_size();
    let mut lines = approval_lines(request, usize::from(host.width()));
    if !request.rememberable {
        let warning = host.theme().sgr(Slot::Warning, host.depth);
        if let Some(first) = lines.iter_mut().find(|line| line.starts_with("warning: ")) {
            *first = styled(&warning, first);
        }
    }
    let lines = host.spaced(RowKind::Notice, &lines);
    let rows = menu.lines(&host.theme(), host.depth, reader.keymap());
    if draw_choice(host, "permission required", &rows, &lines, false).is_err() {
        return ApprovalOutcome::Deny.into();
    }
    let opened = std::time::Instant::now();
    // An action that cannot be remembered runs only after Enter confirms it.
    let mut armed = false;
    loop {
        if host.cancellation.is_cancelled() {
            return ApprovalOutcome::Deny.into();
        }
        let key = reader.poll_choice_key(rune_term::shell::POLL_INTERVAL);
        let idle = key.is_none();
        if let Some(key) = key
            && opened.elapsed() >= APPROVAL_QUARANTINE
        {
            let step = if menu.confirm {
                let step = confirmed_key(&mut armed, key, &mut menu);
                *lock_value(&host.approval_hint) =
                    Some(if armed { CONFIRM_HINT } else { menu.hint() });
                step
            } else {
                approval_key(key, &mut menu)
            };
            match step {
                ApprovalStep::Stay => {}
                ApprovalStep::Answer(ApprovalOutcome::AlwaysForProject) => {
                    if let Some(pattern) = &request.project_pattern {
                        let rule =
                            project_rule_text(&request.tool, pattern, &host.rule_workspace());
                        if confirm_rule(host, reader, &rule) {
                            return ApprovalOutcome::AlwaysForProject.into();
                        }
                        *lock_value(&host.approval_hint) = Some(menu.hint());
                        let rows = menu.lines(&host.theme(), host.depth, reader.keymap());
                        if draw_choice(host, "permission required", &rows, &[], false).is_err() {
                            return ApprovalOutcome::Deny.into();
                        }
                    }
                }
                ApprovalStep::Answer(outcome) => return outcome.into(),
                ApprovalStep::Interrupt => {
                    host.interrupt();
                    return ApprovalOutcome::Deny.into();
                }
                ApprovalStep::Suspend => rune_term::modes::suspend(),
                ApprovalStep::Comment => {
                    *lock_value(&host.approval_hint) = Some(COMMENT_HINT);
                    let typed = approval_comment(host, reader);
                    *lock_value(&host.approval_hint) = Some(menu.hint());
                    match typed {
                        Comment::Sent(message) => {
                            return ApprovalAnswer {
                                outcome: ApprovalOutcome::Deny,
                                message: Some(message),
                                always: false,
                            };
                        }
                        Comment::Back => {}
                        Comment::Interrupt => {
                            host.interrupt();
                            return ApprovalOutcome::Deny.into();
                        }
                    }
                }
            }
        }
        let rows = menu.lines(&host.theme(), host.depth, reader.keymap());
        // Also refreshes dimensions when no input arrives.
        if draw_choice(host, "permission required", &rows, &[], idle).is_err() {
            return ApprovalOutcome::Deny.into();
        }
    }
}

/// Today's date, `YYYY-MM-DD` in UTC.
fn today() -> String {
    jiff::Timestamp::from_millisecond(now_ms())
        .ok()
        .map(|at| at.strftime("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

/// The `[[permission.rules]]` block appended to the user file for a saved
/// rule, starting with an empty line.
fn project_rule_block(rule: &rune_core::config::ConfiguredRule) -> String {
    let quote = |text: &str| toml::Value::String(text.to_owned()).to_string();
    let mut block = format!(
        "\n[[permission.rules]]\ntool = {}\nmatch = {}\ndecision = {}\n",
        quote(&rule.tool),
        quote(&rule.pattern),
        quote(rule.decision.as_str()),
    );
    if let Some(workspace) = &rule.workspace {
        block.push_str("workspace = ");
        block.push_str(&quote(workspace.as_str()));
        block.push('\n');
    }
    if let Some(saved) = &rule.saved {
        block.push_str("saved = ");
        block.push_str(&quote(saved));
        block.push('\n');
    }
    block
}

/// Returns true when an approval may be remembered for the session.
///
/// A command that destroys data or publishes is approved one run at a time,
/// and so is reaching a private network address or leaving the sandbox.
fn rememberable(tool: &str, target: &str) -> bool {
    if matches!(
        tool,
        "web_fetch_private" | "network" | rune_tools::shell::OUTSIDE_SANDBOX
    ) {
        return false;
    }
    // Every command the line runs is read, a script handed to a shell
    // included, so a destructive command after a harmless one is seen,
    // whichever shell the host runs the line in.
    tool != "shell" || crate::auto_review::needs_a_person(target).is_none()
}

/// Asks the model's questions, with the window title saying the user is needed.
fn collect_questions(
    questions: &[Question],
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
) -> Result<Answer> {
    host.set_title_state("waiting for you");
    host.set_progress(4);
    host.notify_unfocused(
        reader.focus(),
        host.turn_elapsed(),
        "waiting for your answer",
    );
    let answer = collect_questions_inner(questions, host, reader);
    host.set_title_state("working");
    host.set_progress(3);
    answer
}

/// Collects every answer without editing or submitting the current draft.
fn collect_questions_inner(
    questions: &[Question],
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
) -> Result<Answer> {
    let mut answers = Vec::with_capacity(questions.len());
    for (index, question) in questions.iter().enumerate() {
        host.cancellation.check()?;
        let mut picker = rune_term::picker::Picker::new(
            format!(
                "answer required ({}/{})",
                index.saturating_add(1),
                questions.len()
            ),
            question
                .options
                .iter()
                .map(|option| transcript::sanitize(&option.label))
                .collect(),
            question.options.len(),
        );
        host.refresh_size();
        let lines = host.spaced(
            RowKind::Notice,
            &question_lines(question, usize::from(host.width())),
        );
        reader.discard_pending();
        draw_choice(
            host,
            picker.title(),
            &picker.rows(&host.theme(), host.depth),
            &lines,
            false,
        )?;
        let opened = std::time::Instant::now();
        loop {
            host.cancellation.check()?;
            let key = reader.poll_choice(rune_term::shell::POLL_INTERVAL);
            let idle = key.is_none();
            if let Some(key) = key
                && opened.elapsed() >= APPROVAL_QUARANTINE
            {
                let chosen = question_key(key, &mut picker, host);
                host.cancellation.check()?;
                if let Some(chosen) = chosen {
                    answers.push(chosen);
                    break;
                }
            }
            draw_choice(
                host,
                picker.title(),
                &picker.rows(&host.theme(), host.depth),
                &[],
                idle,
            )?;
        }
    }
    Ok(Answer::Chosen(answers))
}

/// Keeps the full question and option descriptions available in scrollback.
fn question_lines(question: &Question, width: usize) -> Vec<String> {
    std::iter::once(question.text.clone())
        .chain(question.options.iter().map(|option| {
            option.description.as_ref().map_or_else(
                || option.label.clone(),
                |description| format!("{}: {description}", option.label),
            )
        }))
        .flat_map(|line| rune_term::width::wrap(&transcript::sanitize(&line), width.max(1)))
        .collect()
}

fn question_key(
    key: KeyAction,
    picker: &mut rune_term::picker::Picker,
    host: &SessionHost,
) -> Option<usize> {
    match key {
        KeyAction::Suspend => {
            rune_term::modes::suspend();
            None
        }
        KeyAction::Submit => picker.selected().map(|_| picker.cursor()),
        KeyAction::Up => {
            picker.up();
            None
        }
        KeyAction::Down => {
            picker.down();
            None
        }
        KeyAction::Escape | KeyAction::Cancel | KeyAction::Interrupt => {
            host.interrupt();
            None
        }
        KeyAction::Complete
        | KeyAction::Ignored
        | KeyAction::CycleReasoning
        | KeyAction::ModeCycle
        | KeyAction::TogglePlan
        | KeyAction::EffortCycle
        | KeyAction::ModelCycle
        | KeyAction::Help
        | KeyAction::PasteImage
        | KeyAction::ExpandChip
        | KeyAction::PullQueued
        | KeyAction::Agents
        | KeyAction::Queue
        | KeyAction::Transcript
        | KeyAction::HistorySearch
        | KeyAction::ExternalEditor => None,
    }
}

/// Tools whose target is a path they would change.
const FILE_TOOLS: &[&str] = &[
    "write_file",
    "edit_file",
    "apply_patch",
    "rename_file",
    "create_directory",
];

/// The reason a policy gives when nothing more specific applies; it is not
/// repeated under a request.
const PLAIN_APPROVAL_REASON: &str = "requires approval";

/// Whether the target of an approval for `tool` is a command line.
fn names_command(tool: &str) -> bool {
    matches!(tool, "shell" | rune_tools::shell::OUTSIDE_SANDBOX)
}

/// The request as committed above the menu. Control characters are shown
/// escaped, so what is on screen is what would run; the approved scope is the
/// original text.
fn approval_lines(request: &ApprovalRequest, width: usize) -> Vec<String> {
    let width = width.max(1);
    let escape = |text: &str| escape_controls(text);
    let label = if request.rememberable {
        ""
    } else {
        "warning: "
    };
    let mut lines: Vec<String> = request
        .header
        .iter()
        .flat_map(|header| rune_term::width::wrap(header, width))
        .collect();
    if names_command(&request.tool) {
        lines.extend(rune_term::width::wrap(
            &format!("{label}shell wants to run:"),
            width,
        ));
        let rows = rune_term::width::wrap(&escape(&request.target), width.saturating_sub(4).max(1));
        for (index, row) in rows.into_iter().enumerate() {
            let indent = if index == 0 { "  " } else { "    " };
            lines.push(format!("{indent}{row}"));
        }
        if let Some(cwd) = &request.cwd {
            lines.extend(rune_term::width::wrap(
                &format!("  in {}", escape(cwd)),
                width,
            ));
        }
    } else {
        let verb = if FILE_TOOLS.contains(&request.tool.as_str()) {
            "change"
        } else {
            "use"
        };
        lines.extend(rune_term::width::wrap(
            &format!(
                "{label}{} wants to {verb} {}:",
                escape(&request.tool),
                escape(&request.target)
            ),
            width,
        ));
    }
    if request.reason.trim() != PLAIN_APPROVAL_REASON {
        lines.extend(rune_term::width::wrap(
            &format!("  why: {}", escape(&request.reason)),
            width,
        ));
    }
    lines.extend(request.preview.iter().cloned());
    lines
}

/// Uses the session renderer and reports if the choice cannot be displayed.
///
/// A `paced` redraw that would change nothing on screen writes nothing.
fn draw_choice(
    host: &SessionHost,
    title: &str,
    menu: &[String],
    settled: &[String],
    paced: bool,
) -> Result<()> {
    let _frame = host
        .screen
        .frame
        .lock()
        .map_err(|_| RuneError::new(ErrorCode::Internal, "the frame lock was poisoned"))?;
    let out = host
        .screen
        .live_out
        .lock()
        .ok()
        .and_then(|slot| slot.clone())
        .ok_or_else(|| RuneError::new(ErrorCode::InputRequired, "choice output is unavailable"))?;
    let painted = host.paint_in(
        Some(UiState::Approval),
        settled,
        Some(title),
        &[],
        &[],
        menu,
        (0, 0),
        paced,
    )?;
    if painted.is_empty() {
        return Ok(());
    }
    let mut sink = LockedSink { stream: out };
    sink.write_all(&painted)?;
    sink.flush()?;
    Ok(())
}

/// Runs a turn on its own thread, calling `between` until it finishes.
///
/// The conversation is moved in and handed back: a turn pushes what it learned
/// into the history, and the next turn must see it. Moving it is what lets the
/// worker own it outright rather than sharing it behind a lock the loop would
/// then have to hold.
///
/// A worker that panics hands back the conversation as it stood before the
/// turn. The panic ends that exchange; losing every earlier one with it would
/// turn one defect into the loss of the session. What the worker held is not
/// used, because a turn stopped partway can hold a tool call with no result,
/// and every later request would then be refused.
/// The panic is an internal failure, with its diagnostic returned separately
/// for the closing frame.
fn run_on_worker<R, T, B>(
    history: &mut History,
    turn: T,
    mut between: B,
) -> (Result<R>, Option<String>)
where
    R: Send,
    T: FnOnce(&mut History) -> Result<R> + Send,
    B: FnMut(),
{
    let before = history.clone();
    let mut taken = std::mem::take(history);
    let (returned, result, diagnostic) = std::thread::scope(|scope| {
        let worker = scope.spawn(move || {
            rune_term::input::catch_worker_panic(|| {
                let result = turn(&mut taken);
                (taken, result)
            })
        });
        while !worker.is_finished() {
            between();
        }
        match worker.join().and_then(std::convert::identity) {
            Ok((returned, result)) => (returned, result, None),
            Err(payload) => {
                let message = payload
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| payload.downcast_ref::<&str>().copied())
                    .unwrap_or("non-text panic payload");
                (
                    before,
                    Err(RuneError::new(
                        ErrorCode::Internal,
                        "internal worker failure",
                    )),
                    Some(format!("worker panicked: {message}")),
                )
            }
        }
    });
    *history = returned;
    (result, diagnostic)
}

/// What steerable work produced beside its outcome.
struct Steered<T> {
    /// The work's own result.
    outcome: Result<T>,
    /// A caught worker panic, settled once through the renderer.
    diagnostic: Option<String>,
    /// Corrections the turn took in, in the order they were typed.
    applied: Vec<String>,
    /// Corrections typed after the turn's last boundary, which it never saw.
    unsent: Vec<String>,
    /// Whether the user interrupted the work.
    interrupted: bool,
    /// Whether the work ended on an error other than an interrupt.
    failed: bool,
}

impl<T> Steered<T> {
    /// Builds the report of work that took no input while it ran.
    fn alone(outcome: Result<T>, diagnostic: Option<String>) -> Self {
        let interrupted = matches!(&outcome, Err(err) if err.code() == ErrorCode::Cancelled);
        let failed = outcome.is_err() && !interrupted;
        Self {
            outcome,
            diagnostic,
            applied: Vec::new(),
            unsent: Vec::new(),
            interrupted,
            failed,
        }
    }
}

/// A message that waits for a turn to end, with the images of its draft.
struct Queued {
    text: String,
    /// Each file, its size, and the label that stands for it in the text.
    images: Vec<(std::path::PathBuf, u64, String)>,
}

impl From<String> for Queued {
    fn from(text: String) -> Self {
        Self {
            text,
            images: Vec::new(),
        }
    }
}

impl Queued {
    /// The draft as a message of this text, which has its images as labels.
    fn of(reader: &rune_term::input::KeyReader, text: String) -> Self {
        let mut images = reader.images();
        for (_, _, marker) in &mut images {
            // `[image #1: shot.png 420 KB]` is sent as `[image #1]`.
            if let Some(end) = marker.find(':') {
                marker.truncate(end);
                marker.push(']');
            }
        }
        Self { text, images }
    }

    fn files(&self) -> Vec<std::path::PathBuf> {
        self.images
            .iter()
            .map(|(path, _, _)| path.clone())
            .collect()
    }
}

/// Makes these messages the draft, one after the other, their images attached.
fn put_in_draft(reader: &mut rune_term::input::KeyReader, messages: &[Queued]) {
    reader.replace("");
    for message in messages {
        if message.text.trim().is_empty() {
            continue;
        }
        if !reader.line().is_empty() {
            reader.type_ahead("\n\n");
        }
        let mut rest = message.text.as_str();
        for (path, bytes, label) in &message.images {
            if let Some((before, after)) = rest.split_once(label.as_str()) {
                reader.type_ahead(before);
                reader.attach_image(path.clone(), *bytes);
                rest = after;
            }
        }
        reader.type_ahead(rest);
    }
}

/// Said when a message with an image is sent while a turn runs.
const IMAGE_WAITS: &str = "a message with an image is sent when this turn has finished";

/// Which lane a message typed during a turn went to, newest last.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Lane {
    /// Steering for the running turn.
    Steer,
    /// A new turn after this one.
    Queue,
}

/// Returns the text a draft sends to either lane, paste chips expanded.
fn lane_text(reader: &rune_term::input::KeyReader) -> String {
    reader.expanded_line().trim().to_owned()
}

/// Draws the frame that closes a turn: its settled lines, then the input row.
///
/// The input row shows whatever the reader holds, because a user who typed
/// during the turn is still typing. A correction the turn ended before taking
/// is put back on the line rather than dropped, where one more Enter sends it.
/// Work that was interrupted or failed also returns every queued message, so
/// nothing starts by itself after a turn the user stopped.
fn close_turn(
    host: &SessionHost,
    sink: &mut LockedSink,
    reader: &mut rune_term::input::KeyReader,
    lines: &[String],
    activity: Option<&str>,
    unsent: &[String],
    ended_early: bool,
) -> Result<()> {
    host.refresh_branch();
    let mut notice = activity.map(str::to_owned);
    let mut returned: Vec<Queued> = unsent.iter().cloned().map(Queued::from).collect();
    if ended_early {
        returned.extend(lock_value(&host.queued).drain(..));
    }
    if !returned.is_empty() {
        let count = returned.len();
        returned.push(Queued::of(reader, reader.expanded_line()));
        put_in_draft(reader, &returned);
        notice = Some(if ended_early {
            format!("{count} unsent message(s) returned to the draft")
        } else {
            String::from("the turn ended before this was sent; press Enter to send it")
        });
    }
    let marker = &prompt_marker(host);
    sync_layout(reader, host, marker);
    let (prompt_rows, caret) = transcript::render_draft_at(
        marker,
        reader.line(),
        reader.column(),
        usize::from(host.width()),
    );
    if let Ok(mut typed) = host.typed.lock() {
        *typed = (reader.line().to_owned(), reader.column());
    }
    let mut lines = std::borrow::Cow::Borrowed(lines);
    if let Some(recorder) = &host.recorder
        && let Some(warning) = recorder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_metadata_warning()
    {
        let entry = Entry::warning(warning.to_string());
        host.transcript
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(entry.clone());
        lines.to_mut().extend(host.entry_rows(&[entry]));
    }
    let painted = host.paint(&lines, notice.as_deref(), &prompt_rows, &[], caret)?;
    if !painted.is_empty() {
        sink.write_all(&painted)?;
        sink.flush()?;
    }
    Ok(())
}

/// Restores the main terminal even when rendering fails or unwinds.
struct TranscriptScreen<'a>(&'a SessionHost);

/// Uses the same terminal ownership as the transcript to keep worker output
/// away from the editor and preserve the main screen underneath it.
fn edit_draft(reader: &mut rune_term::input::KeyReader, host: &SessionHost) {
    let screen = {
        let _frame = host
            .screen
            .frame
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        host.screen
            .transcript_open
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let screen = TranscriptScreen(host);
        host.show(b"\x1b[?1049h\x1b[0m\x1b[2J\x1b[H\x1b[?25h");
        rune_term::modes::mark(|modes| modes.alternate_screen = true);
        screen
    };
    let result = reader.edit_external();
    if let Ok(mut typed) = host.typed.lock() {
        *typed = (reader.line().to_owned(), reader.column());
    }
    drop(screen);
    if let Err(error) = result {
        let _frame = host
            .screen
            .frame
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (prompt, caret) = transcript::render_draft_at(
            &prompt_marker(host),
            reader.line(),
            reader.column(),
            usize::from(host.width()),
        );
        let message = format!("external editor failed: {error}");
        let lines = host.spaced(RowKind::Notice, &[transcript::sanitize(&message)]);
        if let Ok(painted) = host.paint(&lines, None, &prompt, &[], caret) {
            host.show(&painted);
        }
    }
}

impl Drop for TranscriptScreen<'_> {
    fn drop(&mut self) {
        {
            let _frame = self
                .0
                .screen
                .frame
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.0.show(b"\x1b[0m\x1b[?1049l\x1b[?25h");
            rune_term::modes::mark(|modes| modes.alternate_screen = false);
            self.0
                .screen
                .transcript_open
                .store(false, std::sync::atomic::Ordering::Relaxed);
        }
        self.0.release_withheld();
    }
}

/// What the viewer reads keys for.
enum ViewerMode {
    /// Scrolling, selecting and expanding.
    Browse,
    /// Typing a search query.
    Search(String),
}

/// The entries the viewer shows: the recorded conversation, the running
/// turn's events and the answer streaming now.
fn viewer_entries(host: &SessionHost) -> Vec<Entry> {
    let mut entries = lock_value(&host.transcript).clone();
    entries.extend(event_entries(host));
    let partial = host.partial_answer();
    if !partial.is_empty() {
        entries.push(Entry::assistant(partial));
    }
    entries
}

/// Changes when anything the viewer shows may have changed.
fn viewer_signature(host: &SessionHost) -> (usize, usize, usize) {
    (
        lock_value(&host.transcript).len(),
        host.events.lock().map_or(0, |events| events.len()),
        host.partial_answer().len(),
    )
}

/// The row saying output arrived below while the viewer is not following.
fn follow_row(new_rows: usize, following: bool) -> Option<String> {
    (!following && new_rows > 0).then(|| format!("{new_rows} new lines below, G to follow"))
}

/// The most bytes of a stored result the viewer reads for one entry.
const VIEWER_RESULT_BYTES: usize = 1024 * 1024;

/// The last retained result handle a tool text names: `result-` and 24
/// lowercase hex characters.
fn result_handle(text: &str) -> Option<rune_tools::result_store::Handle> {
    const DIGITS: usize = 24;
    let mut found = None;
    for (at, _) in text.match_indices("result-") {
        let start = at.saturating_add("result-".len());
        let digits = text.get(start..start.saturating_add(DIGITS));
        let bounded = |byte: Option<&u8>| byte.is_none_or(|byte| !byte.is_ascii_alphanumeric());
        let whole = bounded(
            at.checked_sub(1)
                .and_then(|before| text.as_bytes().get(before)),
        ) && bounded(text.as_bytes().get(start.saturating_add(DIGITS)));
        if whole
            && digits.is_some_and(|digits| {
                digits
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            })
            && let Ok(handle) =
                rune_tools::result_store::Handle::parse(&text[at..start.saturating_add(DIGITS)])
        {
            found = Some(handle);
        }
    }
    found
}

/// Up to [`VIEWER_RESULT_BYTES`] of a stored result, with a row naming how
/// much more the store holds. `None` when the store no longer has it.
fn stored_result(
    store: &rune_tools::result_store::Store,
    handle: &rune_tools::result_store::Handle,
) -> Option<String> {
    let (_, total, _) = store.describe(handle)?;
    let total = usize::try_from(total).unwrap_or(usize::MAX);
    let mut body = String::new();
    while body.len() < total.min(VIEWER_RESULT_BYTES) {
        let want = VIEWER_RESULT_BYTES
            .saturating_sub(body.len())
            .min(rune_tools::result_store::MAX_READ_BYTES);
        let read = store.read(handle, body.len(), want).ok()?;
        if read.text.is_empty() {
            break;
        }
        body.push_str(&read.text);
    }
    let more = total.saturating_sub(body.len());
    if more > 0 {
        if !body.ends_with('\n') {
            body.push('\n');
        }
        let _ = write!(body, "[{more} more bytes in {handle}]");
    }
    Some(body)
}

/// The diff an `edit_file` or `apply_patch` call entry stands for.
fn call_diff(
    text: &str,
    style: &rune_term::diff::DiffStyle,
    width: usize,
    ascii: bool,
) -> Option<Vec<String>> {
    use rune_term::diff::{DiffLine, Hunk, Op};
    let (name, arguments) = text.split_once(' ')?;
    let arguments: serde_json::Value = serde_json::from_str(arguments).ok()?;
    let render = |hunks: &[Hunk<'_>]| {
        (!hunks.is_empty()).then(|| rune_term::diff::render(hunks, style, None, width, ascii))
    };
    match name {
        "edit_file" => {
            let pairs = rune_tools::preview::edit_pairs(&arguments);
            if pairs
                .iter()
                .all(|(old, new)| old.is_empty() && new.is_empty())
            {
                return None;
            }
            render(&edit_hunks(&pairs, None))
        }
        "apply_patch" => {
            let input = arguments.get("input")?.as_str()?;
            let mut hunks = vec![Hunk { lines: Vec::new() }];
            for line in input.lines() {
                let (op, rest) = match line.split_at_checked(1) {
                    Some(("+", rest)) => (Op::Added, rest),
                    Some(("-", rest)) => (Op::Removed, rest),
                    Some((" ", rest)) => (Op::Context, rest),
                    _ => {
                        if hunks.last().is_some_and(|hunk| !hunk.lines.is_empty()) {
                            hunks.push(Hunk { lines: Vec::new() });
                        }
                        continue;
                    }
                };
                if let Some(hunk) = hunks.last_mut() {
                    hunk.lines.push(DiffLine {
                        op,
                        old: None,
                        new: None,
                        text: rest,
                    });
                }
            }
            hunks.retain(|hunk| !hunk.lines.is_empty());
            render(&hunks)
        }
        _ => None,
    }
}

/// What an expanded tool entry shows: its diff, its stored result, or the
/// recorded text.
fn tool_expansion(
    entry: &Entry,
    store: Option<&rune_tools::result_store::Store>,
    style: &rune_term::diff::DiffStyle,
    width: usize,
    ascii: bool,
) -> transcript::Expansion {
    if let Some(rows) = call_diff(&entry.text, style, width, ascii) {
        return transcript::Expansion::Rows(rows);
    }
    let Some(handle) = result_handle(&entry.text) else {
        return transcript::Expansion::Recorded;
    };
    match store.and_then(|store| stored_result(store, &handle)) {
        Some(body) => transcript::Expansion::Text(body),
        None => transcript::Expansion::Text(format!(
            "{}\n[full output no longer stored]",
            entry.text.trim_end()
        )),
    }
}

/// Supplies an expansion for every expanded tool entry that has none yet.
fn fill_expansions(
    details: &mut transcript::ToolDetails,
    store: Option<&rune_tools::result_store::Store>,
    style: &rune_term::diff::DiffStyle,
    width: usize,
    ascii: bool,
) {
    for index in details.pending() {
        let expansion = tool_expansion(&details.entries()[index], store, style, width, ascii);
        details.set_expansion(index, expansion);
    }
}

/// The whole transcript as plain text at 100 columns, everything expanded.
fn pager_text(
    entries: Vec<Entry>,
    store: Option<&rune_tools::result_store::Store>,
    ascii: bool,
) -> String {
    const WIDTH: usize = 100;
    let mut details = transcript::ToolDetails::new(entries);
    details.toggle_all();
    let style = rune_term::diff::DiffStyle::plain();
    fill_expansions(&mut details, store, &style, WIDTH, ascii);
    let rows = details
        .expanded_rows(Display {
            width: WIDTH,
            ascii,
            ..Display::default()
        })
        .rows;
    let mut text = String::new();
    for row in rows {
        text.push_str(transcript::sanitize(&row).trim_end());
        text.push('\n');
    }
    text
}

/// Shows the conversation on the alternate screen and keeps it current while
/// a turn streams. The reader's composer is never replaced, so its caret,
/// recall state and kill buffer survive intact.
fn view_transcript(reader: &mut rune_term::input::KeyReader, host: &SessionHost) -> Result<()> {
    host.hint_used(crate::hints::Hint::Transcript);
    view_with(reader, host, &ViewerSource::Session)
}

/// Opens fixed text in the viewer, from its top, such as `/help`.
fn view_text(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    entries: Vec<Entry>,
) -> Result<()> {
    view_with(reader, host, &ViewerSource::Fixed(entries))
}

/// Opens one subagent's transcript, read only, kept current while it works.
fn view_agent(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    board: &crate::agent_board::Board,
    seq: u64,
) -> Result<()> {
    view_with(reader, host, &ViewerSource::Agent(board, seq))
}

/// What the viewer shows.
enum ViewerSource<'a> {
    /// The live session.
    Session,
    /// Entries that never change.
    Fixed(Vec<Entry>),
    /// One subagent's transcript, by its ordinal on the board.
    Agent(&'a crate::agent_board::Board, u64),
}

impl ViewerSource<'_> {
    /// Changes when anything the source shows may have changed.
    fn signature(&self, host: &SessionHost) -> (usize, usize, usize) {
        match self {
            Self::Session => viewer_signature(host),
            Self::Fixed(_) => (0, 0, 0),
            Self::Agent(board, seq) => board.version(*seq).map_or((0, 0, 0), |(version, state)| {
                (
                    usize::try_from(version).unwrap_or(usize::MAX),
                    usize::from(state.is_live()),
                    0,
                )
            }),
        }
    }

    /// The entries as they stand.
    fn entries(&self, host: &SessionHost) -> Vec<Entry> {
        match self {
            Self::Session => viewer_entries(host),
            Self::Fixed(entries) => entries.clone(),
            Self::Agent(board, seq) => board.transcript(*seq),
        }
    }
}

/// The viewer over the live session, a subagent, or fixed entries.
fn view_with(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    source: &ViewerSource<'_>,
) -> Result<()> {
    use rune_term::input::TranscriptAction;

    host.refresh_size();
    let mut size = (
        host.width(),
        host.screen
            .height
            .load(std::sync::atomic::Ordering::Relaxed),
    );
    let mut signature = source.signature(host);
    let live = !matches!(source, ViewerSource::Fixed(_));
    let mut details = match source {
        ViewerSource::Session => transcript::ToolDetails::new(viewer_entries(host))
            .with_cache(Arc::clone(&host.viewer_cache)),
        other => transcript::ToolDetails::new(other.entries(host)),
    };
    let style = host.diff_style();
    let display = |width: u16| Display {
        width: usize::from(width),
        ascii: host.ascii,
        ..Display::default()
    };
    let expand = |details: &mut transcript::ToolDetails, width: u16| {
        let store = lock_value(&host.results);
        fill_expansions(
            details,
            store.as_ref(),
            &style,
            usize::from(width),
            host.ascii,
        );
    };
    let mut built = details.rows(display(size.0));
    let mut view = rune_term::screen::Transcript::new(std::mem::take(&mut built.rows));
    if live {
        view.jump(usize::MAX, view.body(size.1.saturating_sub(1)));
    }
    let mut starts = built.starts;
    let mut mode = ViewerMode::Browse;
    let mut following = live;
    let mut new_rows = 0_usize;
    let mut notice: Option<String> = None;
    let mut surface = rune_term::frame::FrameSurface::new(size.0, size.1)?;
    let _screen = {
        let _frame = host
            .screen
            .frame
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        host.screen
            .transcript_open
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let screen = TranscriptScreen(host);
        host.show(b"\x1b[?1049h\x1b[0m\x1b[2J\x1b[H\x1b[?25l");
        rune_term::modes::mark(|modes| modes.alternate_screen = true);
        screen
    };
    // Rebuilds the rows, keeping the top row and the search unless `top` says
    // where the view goes.
    let rebuild =
        |view: &mut rune_term::screen::Transcript, rows: Vec<String>, top: usize, height: usize| {
            let query = view.query().map(str::to_owned);
            *view = rune_term::screen::Transcript::new(rows);
            if let Some(query) = query {
                view.search(&query, height);
            }
            view.jump(top, height);
        };

    let mut redraw = true;
    loop {
        host.refresh_size();
        let next_size = (
            host.width(),
            host.screen
                .height
                .load(std::sync::atomic::Ordering::Relaxed),
        );
        let resized = next_size != size;
        let next_signature = if live {
            source.signature(host)
        } else {
            signature
        };
        let grown = next_signature != signature;
        if resized || grown {
            size = next_size;
            if grown {
                signature = next_signature;
                details.replace(source.entries(host));
            }
            if resized {
                // Expansions drawn as rows were cut to the old width.
                details.forget_expansions();
                surface = rune_term::frame::FrameSurface::new(size.0, size.1)?;
                // Resizing can leave stale cells anywhere on the alternate screen.
                host.show(b"\x1b[2J");
            }
            expand(&mut details, size.0);
            let height = view.body(size.1.saturating_sub(1));
            let before = view.len();
            let built = details.rows(display(size.0));
            starts = built.starts;
            let top = if following { usize::MAX } else { view.top() };
            rebuild(&mut view, built.rows, top, height);
            if !following {
                new_rows = new_rows.saturating_add(view.len().saturating_sub(before));
            }
            redraw = true;
        }
        let height = view.body(size.1.saturating_sub(1));
        if redraw {
            let mut lines = Vec::with_capacity(size.1.into());
            if let Some(header) = view.header() {
                lines.push(header);
            }
            lines.extend(view.visible(height).iter().cloned());
            lines.resize(usize::from(size.1.saturating_sub(1)), String::new());
            let below = view.len().saturating_sub(view.top().saturating_add(height));
            let dim = |text: &str| {
                let theme = host.theme();
                format!(
                    "{}{text}{}",
                    theme.sgr(Slot::Dim, host.depth),
                    rune_term::engine::Style::RESET
                )
            };
            let width = usize::from(size.0);
            let footer = match &mode {
                ViewerMode::Search(query) => format!("/{query}"),
                ViewerMode::Browse => notice
                    .clone()
                    .or_else(|| follow_row(new_rows.min(below), following).map(|row| dim(&row)))
                    .unwrap_or_else(|| dim(&footer::fitted_hints(UiState::Viewer, width))),
            };
            let target = rune_term::frame::compose(
                &rune_term::frame::Regions::new(&lines, &[footer]),
                size.0,
                size.1,
            )?;
            let painted = surface.commit(&target)?;
            host.show(&painted.bytes);
        }
        let typing = matches!(mode, ViewerMode::Search(_));
        let action = reader.poll_transcript(std::time::Duration::from_millis(50), typing);
        redraw = !matches!(action, Some(TranscriptAction::Ignored) | None);
        let Some(action) = action else {
            continue;
        };
        if redraw {
            notice = None;
        }
        if let ViewerMode::Search(query) = &mut mode {
            match action {
                TranscriptAction::Char(c) => query.push(c),
                TranscriptAction::Backspace => {
                    query.pop();
                }
                TranscriptAction::Enter => {
                    let query = std::mem::take(query);
                    mode = ViewerMode::Browse;
                    if !view
                        .search(&query, view.body(size.1.saturating_sub(1)))
                        .is_empty()
                    {
                        following = false;
                    }
                }
                TranscriptAction::Close => mode = ViewerMode::Browse,
                _ => {}
            }
            continue;
        }
        match action {
            TranscriptAction::Close => break,
            TranscriptAction::Up => {
                view.scroll_up(1);
                following = false;
            }
            TranscriptAction::Down => view.scroll_down(1, height),
            TranscriptAction::PageUp => {
                view.page_up(height);
                following = false;
            }
            TranscriptAction::PageDown => view.page_down(height),
            TranscriptAction::Top => {
                view.jump(0, height);
                following = false;
            }
            TranscriptAction::Bottom => {
                view.jump(usize::MAX, height);
                following = true;
                new_rows = 0;
            }
            TranscriptAction::Search => mode = ViewerMode::Search(String::new()),
            TranscriptAction::NextMatch | TranscriptAction::PreviousMatch => {
                if !view.matches().is_empty() {
                    if action == TranscriptAction::NextMatch {
                        view.next_match(height);
                    } else {
                        view.previous_match(height);
                    }
                    following = false;
                }
            }
            TranscriptAction::Pager => {
                let text = pager_text(
                    details.entries().to_vec(),
                    lock_value(&host.results).as_ref(),
                    host.ascii,
                );
                if let Err(error) = reader.page(&text) {
                    notice = Some(format!("could not open a pager: {error}"));
                }
                host.show(b"\x1b[0m\x1b[2J\x1b[H\x1b[?25l");
                surface = rune_term::frame::FrameSurface::new(size.0, size.1)?;
            }
            TranscriptAction::NextTool
            | TranscriptAction::PreviousTool
            | TranscriptAction::ToggleTool
            | TranscriptAction::Expand
            | TranscriptAction::ExpandAll => {
                match action {
                    TranscriptAction::NextTool => details.select(false),
                    TranscriptAction::PreviousTool => details.select(true),
                    TranscriptAction::ExpandAll => details.toggle_all(),
                    _ => {
                        if details.selected().is_none() {
                            details.select_from_row(view.top(), &starts);
                        }
                        details.toggle();
                    }
                }
                expand(&mut details, size.0);
                let built = details.rows(display(size.0));
                starts = built.starts;
                let top = if action == TranscriptAction::ExpandAll {
                    if following { usize::MAX } else { view.top() }
                } else {
                    following = false;
                    built.selected.unwrap_or(view.top())
                };
                rebuild(&mut view, built.rows, top, height);
            }
            TranscriptAction::Char(_)
            | TranscriptAction::Backspace
            | TranscriptAction::Enter
            | TranscriptAction::Ignored => {}
        }
    }
    Ok(())
}

/// Keeps a session's retained tool results in its directory, so a resumed
/// session can still read them. Returns the notice to show when that fails.
pub(crate) fn attach_results(
    history: &mut History,
    paths: &Paths,
    id: &SessionId,
) -> Option<String> {
    history
        .attach_result_directory(paths.session_dir(id).join(rune_session::fork::RESULTS_DIR))
        .err()
        .map(|err| format!("stored tool results will not survive a restart: {err}"))
}

/// Adds process interruption boundaries to the saved transcript without putting
/// those display notices into the conversation sent to the provider.
fn resumed_entries(history: &History, state: &rune_session::store::SessionState) -> Vec<Entry> {
    use rune_session::event::SessionEvent;
    use rune_term::transcript::Speaker;

    let mut boundaries = std::collections::BTreeSet::new();
    let mut messages = 0_usize;
    for frame in rune_session::replay::replay_events(&state.events) {
        match &frame.event {
            SessionEvent::UserMessage { .. } => messages = messages.saturating_add(1),
            SessionEvent::AssistantMessage { text, .. } if !text.is_empty() => {
                messages = messages.saturating_add(1);
            }
            SessionEvent::TurnInterrupted { .. } => {
                boundaries.insert(messages);
            }
            _ => {}
        }
    }
    messages = 0;
    let mut entries = Vec::new();
    for entry in history_entries(history.turns()) {
        if matches!(entry.speaker, Speaker::User | Speaker::Assistant) {
            messages = messages.saturating_add(1);
        }
        entries.push(entry);
        if boundaries.remove(&messages) {
            entries.push(Entry::notice("interrupted"));
        }
    }
    if let Some(stop) = unfinished_stop(state, history) {
        entries.push(Entry::notice(crate::continue_turn::offer(stop)));
    } else if interrupted_prompt(state).is_some() {
        entries.push(Entry::notice(INTERRUPTED_LAST_TURN));
    }
    entries
}

/// Where the session's last turn stopped, when it can be continued.
fn unfinished_stop(
    state: &rune_session::store::SessionState,
    history: &History,
) -> Option<crate::continue_turn::StopPoint> {
    crate::continue_turn::classify(state, history)
        .ok()
        .map(|unfinished| unfinished.stop)
}

/// Said when Enter continues a resumed turn that stopped part way.
const CONTINUING_TURN: &str = "continuing the turn that stopped";

/// Said on resume when the session's last turn never finished.
const INTERRUPTED_LAST_TURN: &str =
    "the last turn was interrupted before it finished; /retry runs it again";

/// The prompt of the session's last turn when that turn was interrupted
/// rather than finished, cancelled or failed: what `/retry` sends again.
fn interrupted_prompt(state: &rune_session::store::SessionState) -> Option<String> {
    use rune_session::event::SessionEvent;
    let mut prompt = None;
    let mut interrupted = false;
    for frame in rune_session::replay::replay_events(&state.events) {
        match &frame.event {
            SessionEvent::UserMessage { text } => prompt = Some(text.clone()),
            SessionEvent::TurnInterrupted { .. } => interrupted = true,
            SessionEvent::TurnFinished { .. }
            | SessionEvent::TurnCancelled { .. }
            | SessionEvent::TurnFailed { .. }
            | SessionEvent::TurnStarted { .. } => interrupted = false,
            _ => {}
        }
    }
    prompt.filter(|_| interrupted)
}

/// Projects recorded messages in order, keeping tool arguments and result bodies.
fn history_entries(turns: &[rune_agent::history::Turn]) -> Vec<Entry> {
    use rune_net::message::{ContentPart, Role};
    turns
        .iter()
        .flat_map(|turn| {
            turn.parts.iter().map(|part| match part {
                ContentPart::Text { text } => match turn.role {
                    Role::User => Entry::user(text.clone()),
                    Role::Assistant => Entry::assistant(text.clone()),
                    Role::Tool => Entry::tool(text.clone()),
                    Role::System => Entry::notice(text.clone()),
                },
                ContentPart::Reasoning { text } => Entry::reasoning(text.clone()),
                ContentPart::ToolCall {
                    name, arguments, ..
                } => Entry::tool(format!("{name} {arguments}")),
                ContentPart::ToolResult {
                    name,
                    content,
                    is_error,
                    ..
                } => Entry::tool(format!(
                    "{name}{}:\n{content}",
                    if *is_error { " (error)" } else { "" }
                )),
                ContentPart::Image { image } => {
                    Entry::notice(format!("image {} ({})", image.id, image.media_type))
                }
            })
        })
        .collect()
}

/// The viewer's rows for entries nobody has expanded or selected yet.
#[cfg(test)]
fn full_transcript_rows(entries: &[Entry], cols: u16, ascii: bool) -> Vec<String> {
    transcript::ToolDetails::new(entries.to_vec())
        .rows(Display {
            width: usize::from(cols),
            ascii,
            ..Display::default()
        })
        .rows
}

/// Waits for a line to be submitted, drawing the prompt as it is typed.
///
/// Returns the submitted input, or `None` when the user asked to leave. The
/// cursor is placed at the editor's caret within the visible draft.
///
/// `recall` supplies earlier prompts for the up and down arrows. Passing an
/// empty slice leaves those keys doing nothing, which is what a session with no
/// recorded history wants.
fn await_submission(
    commands: &[CommandCandidate<'_>],
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    prompts: RecordedPrompts<'_>,
    context: &ExecutionContext,
    limits: &rune_tools::workspace::FileLimits,
) -> Result<Option<Input>> {
    let recall = prompts.here;
    // Recorded prompts followed by cleared drafts, rebuilt after each clear.
    let mut recall_list = host.recall_list(recall);
    let mut gestures = IdleGestures::default();
    // Which completion row is highlighted. While the dropdown is open the
    // arrows move it rather than walking the prompt history, because the list is
    // what the user is looking at.
    let mut selected = 0_usize;
    let mut paths: Option<crate::path_completion::Paths> = None;
    // The draft an `@` menu was closed over; it stays closed until the draft changes.
    let mut dismissed: Option<String> = None;
    let mut mention_open = false;
    // The line naming a mode just chosen, and when it is taken down.
    let mut flash: Option<(String, std::time::Instant)> = None;
    // The values of the command whose argument is being typed, read once when
    // its menu opens.
    let mut values: Option<(String, CommandValues)> = None;

    loop {
        let typed = value_query(reader.line())
            .map(|(name, partial, _)| (name.to_owned(), partial.to_owned()));
        match &typed {
            Some((name, _)) if values.as_ref().is_none_or(|(held, _)| held != name) => {
                values = command_values(host, name).map(|found| (name.clone(), found));
            }
            Some(_) => {}
            None => values = None,
        }
        let value_menu = typed
            .as_ref()
            .zip(values.as_ref())
            .map(|((_, partial), (_, found))| {
                value_rows(
                    &matching_values(found, partial),
                    found.1.as_deref(),
                    selected,
                    &host.theme(),
                    host.depth(),
                    host.menu_room(),
                )
            });
        if dismissed.as_deref() != Some(reader.line()) {
            dismissed = None;
        }
        let mention = if paths.is_none() && dismissed.is_none() {
            Mentions::at(host, reader.line(), reader.cursor_byte())
        } else {
            None
        };
        if mention.is_some() && !mention_open {
            host.files.refresh_if_stale(context.workspace());
        }
        mention_open = mention.is_some();
        let rows = if let Some(paths) = &paths {
            path_completion_rows(
                paths,
                selected,
                &host.theme(),
                host.depth(),
                host.menu_room(),
            )
        } else if let Some(menu) = &mention {
            mention_rows(
                menu,
                selected,
                &host.theme(),
                host.depth(),
                host.menu_room(),
            )
        } else if let Some(rows) = value_menu.clone() {
            rows
        } else {
            completion_rows(
                commands,
                reader.line(),
                selected,
                &host.theme(),
                host.depth(),
                host.menu_room(),
            )
        };
        host.show_asides();
        // The setup card takes the place under the prompt that no menu needs.
        let card = if rows.is_empty() {
            setup::card_rows(host)
        } else {
            Vec::new()
        };
        let below = if rows.is_empty() { &card } else { &rows };
        let notice = flash.as_ref().map(|(line, _)| line.as_str());
        host.on_chip
            .store(reader.caret_on_chip(), std::sync::atomic::Ordering::Relaxed);
        draw_prompt(reader, host, out, below, &prompt_marker(host), notice)?;

        let draft = reader.line().to_owned();
        let caret = reader.cursor_byte();
        reader.set_menu_open(!below.is_empty());
        reader.set_images_allowed(host.image_refusal().is_none());
        // A size that has not settled yet is drawn once it has, so the wait
        // for a key ends then.
        let mut wait = host.resize_wait();
        if let Some((_, until)) = &flash {
            let left = until.saturating_duration_since(std::time::Instant::now());
            wait = Some(wait.map_or(left, |wait| wait.min(left)));
        }
        if let Some(due) = host.setup.wait() {
            wait = Some(wait.map_or(due, |wait| wait.min(due)));
        }
        // The first index build is drawn when it lands, without a key.
        if mention.as_ref().is_some_and(|menu| menu.matches.is_none()) {
            wait = Some(wait.map_or(INDEX_POLL, |wait| wait.min(INDEX_POLL)));
        }
        // An answer on the side is printed when it lands.
        if host.asides.pending() {
            wait = Some(wait.map_or(INDEX_POLL, |wait| wait.min(INDEX_POLL)));
        }
        // A draft change not yet saved is saved once its interval has passed,
        // even when no further key arrives.
        if let Some(due) = lock_value(&host.autosave)
            .as_mut()
            .and_then(|autosave| autosave.due_in(&reader.expanded_line()))
        {
            wait = Some(wait.map_or(due, |wait| wait.min(due)));
        }
        reader.set_context(rune_term::keys::Context::Editor);
        let key = match wait {
            Some(wait) => reader.poll_key(wait),
            None => Some(reader.read_key()),
        };
        reader.set_context(rune_term::keys::Context::Menu);
        reader.set_menu_open(false);
        let Some(key) = key else {
            if flash
                .as_ref()
                .is_some_and(|(_, until)| std::time::Instant::now() >= *until)
            {
                flash = None;
            }
            if let Some(autosave) = lock_value(&host.autosave).as_mut() {
                autosave.observe(&reader.expanded_line());
            }
            continue;
        };
        if key == KeyAction::TogglePlan {
            host.toggle_plan();
            continue;
        }
        if key == KeyAction::Help {
            show_key_overlay(reader, host, out)?;
            continue;
        }
        if key == KeyAction::PasteImage {
            if let Some(refusal) = host.image_refusal() {
                host.commit_lines(&[refusal]);
            } else if let Some(path) = crate::clipboard::read_image(
                &host.usage_paths.clone().unwrap_or_else(Paths::from_process),
                &host.session_id_name(),
            ) {
                let bytes = std::fs::metadata(&path).map_or(0, |meta| meta.len());
                reader.attach_image(path, bytes);
            }
            continue;
        }
        if reader.take_image_refusal()
            && let Some(refusal) = host.image_refusal()
        {
            host.commit_lines(&[refusal]);
        }
        if key == KeyAction::ModeCycle {
            let line = cycle_mode(host);
            flash = std::time::Instant::now()
                .checked_add(std::time::Duration::from_secs(1))
                .map(|until| (line, until));
            continue;
        }
        if matches!(key, KeyAction::EffortCycle | KeyAction::ModelCycle) {
            let line = if key == KeyAction::EffortCycle {
                cycle_effort(host)
            } else {
                cycle_model(host)
            };
            flash = std::time::Instant::now()
                .checked_add(std::time::Duration::from_secs(2))
                .map(|until| (line, until));
            continue;
        }
        match setup::card_key(host, reader, key, !rows.is_empty()) {
            setup::CardKey::Unused => {}
            setup::CardKey::Used => continue,
            // The draft stays where it is: it is not what was submitted.
            setup::CardKey::Submit(input) => return Ok(Some(input)),
        }
        // Resize and other non-edit events still redraw the prompt, but must
        // not reset its completion selection or dismiss an open path menu.
        if key == KeyAction::Ignored && reader.line() == draft && reader.cursor_byte() == caret {
            continue;
        }
        if key == KeyAction::Transcript {
            view_transcript(reader, host)?;
            continue;
        }
        if key == KeyAction::ExpandChip {
            reader.expand_chip_at_caret();
            selected = 0;
            paths = None;
            continue;
        }
        if key == KeyAction::ExternalEditor {
            edit_draft(reader, host);
            selected = 0;
            paths = None;
            continue;
        }
        if key == KeyAction::HistorySearch {
            search_prompt_history(reader, host, out, recall, prompts.all)?;
            selected = 0;
            paths = None;
            continue;
        }
        if paths.is_none()
            && let Some((_, found)) = &values
            && value_key(key, reader, found, &mut selected)
        {
            continue;
        }
        if let Some(menu) = &mention
            && mention_key(key, reader, menu, &mut selected, &mut dismissed)
        {
            continue;
        }
        if path_key(
            commands,
            key,
            reader,
            &mut paths,
            &mut selected,
            context,
            limits,
            &host.files,
        ) {
            continue;
        }
        if key == KeyAction::Suspend {
            // A stopped session is often killed; its draft is kept first.
            if let Some(autosave) = lock_value(&host.autosave).as_mut() {
                autosave.flush(&reader.expanded_line());
            }
            suspend_session(host, out)?;
            continue;
        }
        if key == KeyAction::CycleReasoning {
            host.cycle_reasoning();
            continue;
        }
        // After a resume that found the last turn unfinished, Enter on an
        // empty draft continues it and Escape dismisses the offer.
        if reader.line().trim().is_empty() && lock_value(&host.continue_offer).is_some() {
            if key == KeyAction::Submit {
                return Ok(Some(Input::Prompt(String::new())));
            }
            if key == KeyAction::Escape {
                lock_value(&host.continue_offer).take();
                continue;
            }
        }
        // After a retryable failure, Enter on an empty draft sends the message
        // again and Escape dismisses the offer.
        let last = lock_value(&host.last_failed).clone();
        if key == KeyAction::Submit
            && let Some(text) = retry_on_enter(reader.line(), last.as_ref())
        {
            return Ok(Some(Input::Prompt(text)));
        }
        if key == KeyAction::Escape
            && reader.line().is_empty()
            && last
                .as_ref()
                .is_some_and(|(_, recovery)| *recovery == Recovery::Retry)
        {
            lock_value(&host.last_failed).take();
            continue;
        }
        if let Some(autosave) = lock_value(&host.autosave).as_mut() {
            autosave.observe(&reader.expanded_line());
        }
        let had_draft = !reader.line().is_empty();
        let images = draft_images(reader);
        let step = idle_key(
            commands,
            key,
            reader,
            &mut selected,
            &rows,
            &recall_list,
            &mut gestures,
        );
        if let Some(text) = gestures.cleared.take() {
            host.save_cleared(&text);
            recall_list = host.recall_list(recall);
        }
        if let Some(hint) = gestures.hint.take() {
            flash = std::time::Instant::now()
                .checked_add(rune_term::shell::INTERRUPT_WINDOW)
                .map(|until| (hint.to_owned(), until));
        }
        match step {
            // Clearing the draft abandons the prompt a command prepared, and
            // the model it chose with it.
            Idle::Stay
                if had_draft
                    && reader.line().is_empty()
                    && matches!(key, KeyAction::Escape | KeyAction::Cancel) =>
            {
                lock_value(&host.pending_model).take();
            }
            Idle::Stay => {}
            Idle::Leave => {
                host.on_chip
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                host.clear_draft();
                return Ok(None);
            }
            Idle::Submit(input) => {
                take_submission(host, &input, images);
                return Ok(Some(input));
            }
        }
    }
}

/// The image files attached to the draft.
fn draft_images(reader: &rune_term::input::KeyReader) -> Vec<std::path::PathBuf> {
    reader
        .images()
        .into_iter()
        .map(|(path, _, _)| path)
        .collect()
}

/// Records what an input taken out of the draft brings along: its images, the
/// files it mentions, and that it no longer has to be kept.
fn take_submission(host: &SessionHost, input: &Input, images: Vec<std::path::PathBuf>) {
    host.on_chip
        .store(false, std::sync::atomic::Ordering::Relaxed);
    host.clear_draft();
    *lock_value(&host.pending_images) = images;
    let Input::Prompt(text) = input else {
        return;
    };
    for mention in mentions(text) {
        let (path, range) = split_line_range(&mention);
        host.touch(path);
        host.hint_used(crate::hints::Hint::Mention);
        if let Some(range) = range
            && let Some(block) = line_range_block(host.context.workspace(), path, range)
        {
            lock_value(&host.user_shell).push(block);
        }
    }
}

/// Draws the key overlay under the prompt until any key, which is ignored.
fn show_key_overlay(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
) -> Result<()> {
    reader.with_temporary_line(|overlay| {
        loop {
            let theme = host.theme();
            let accent = theme.sgr(Slot::Accent, host.depth);
            let dim = theme.sgr(Slot::Dim, host.depth);
            let reset = if accent.is_empty() { "" } else { RESET };
            let mut rows = rune_term::keys::help_rows(
                overlay.keymap(),
                usize::from(host.width()),
                &accent,
                reset,
            );
            let room = host.menu_room().max(1);
            if rows.len() >= room {
                rows.truncate(room.saturating_sub(1));
                rows.push(styled(&dim, "... resize or press any key"));
            } else {
                rows.push(styled(&dim, "type ? after other text to insert it"));
            }
            draw_prompt(overlay, host, out, &rows, &prompt_marker(host), None)?;
            if next_key(overlay, host).is_some() {
                return Ok(());
            }
        }
    })
}

/// A filesystem menu is opened only by Tab and discarded when the draft changes.
#[allow(clippy::too_many_arguments)]
fn path_key(
    commands: &[CommandCandidate<'_>],
    key: KeyAction,
    reader: &mut rune_term::input::KeyReader,
    paths: &mut Option<crate::path_completion::Paths>,
    selected: &mut usize,
    context: &ExecutionContext,
    limits: &rune_tools::workspace::FileLimits,
    files: &crate::file_index::SharedIndex,
) -> bool {
    if let Some(open) = paths {
        match key {
            KeyAction::Submit | KeyAction::Complete => {
                if let Some(chosen) = open.matches.get(*selected) {
                    reader.complete_path(open.range.clone(), chosen);
                }
                *paths = None;
                *selected = 0;
                return true;
            }
            KeyAction::Up | KeyAction::Down => {
                *selected = if key == KeyAction::Up {
                    selected.saturating_sub(1)
                } else {
                    selected
                        .saturating_add(1)
                        .min(open.matches.len().saturating_sub(1))
                };
                return true;
            }
            KeyAction::Escape => {
                *paths = None;
                *selected = 0;
                return true;
            }
            _ => *paths = None,
        }
    }
    if key != KeyAction::Complete
        || completion_matches(commands, reader.line()) > 0
        || matches!(Input::parse(reader.line()), Input::Command { .. })
    {
        return false;
    }
    let snapshot = files.snapshot_since();
    let choices = crate::path_completion::Paths::collect_since(
        reader.line(),
        reader.cursor_byte(),
        context,
        limits,
        snapshot
            .as_ref()
            .map(|(paths, started)| (paths.as_slice(), Some(*started))),
    );
    *selected = 0;
    if choices.matches.len() == 1 {
        if let Some(chosen) = choices.matches.first() {
            reader.complete_path(choices.range, chosen);
        }
    } else if !choices.matches.is_empty() {
        *paths = Some(choices);
    }
    true
}

fn path_completion_rows(
    paths: &crate::path_completion::Paths,
    selected: usize,
    theme: &Theme,
    depth: ColorDepth,
    room: usize,
) -> Vec<String> {
    let count = paths.matches.len();
    let window = completion_window(count, selected, menu_window(count, COMPLETION_WINDOW, room));
    let accent = theme.sgr(Slot::Accent, depth);
    let dim = theme.sgr(Slot::Dim, depth);
    let mut rows: Vec<_> = window
        .clone()
        .filter_map(|index| {
            paths.matches.get(index).map(|path| {
                if index == selected {
                    styled(&accent, &format!("> {path}"))
                } else {
                    styled(&dim, &format!("  {path}"))
                }
            })
        })
        .collect();
    if count > window.len() && rows.len() < room {
        rows.push(styled(
            &dim,
            &format!(
                "  {}-{} of {count}",
                window.start.saturating_add(1),
                window.end
            ),
        ));
    }
    rows
}

/// Paths a menu ranks for one `@` mention.
const MENTION_LIMIT: usize = 50;

/// How often an open `@` menu looks for the first index build.
const INDEX_POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// The `@` token ending at the caret: its range and the query typed after `@`.
///
/// The `@` must start the line or follow whitespace, so an email address
/// stays text.
fn mention_at(line: &str, caret: usize) -> Option<(std::ops::Range<usize>, &str)> {
    let head = line.get(..caret)?;
    let start = head
        .char_indices()
        .rev()
        .find(|(_, ch)| ch.is_whitespace())
        .map_or(0, |(at, ch)| at.saturating_add(ch.len_utf8()));
    let query = head.get(start..)?.strip_prefix('@')?;
    let end = line
        .get(caret..)?
        .find(char::is_whitespace)
        .map_or(line.len(), |offset| caret.saturating_add(offset));
    Some((start..end, query))
}

/// The open `@` menu.
#[derive(Debug)]
struct Mentions {
    range: std::ops::Range<usize>,
    query: String,
    /// `None` until the first index build finishes.
    matches: Option<Vec<String>>,
    truncated: bool,
}

impl Mentions {
    fn at(host: &SessionHost, line: &str, caret: usize) -> Option<Self> {
        let (range, query) = mention_at(line, caret)?;
        let matches = host.files.snapshot().map(|paths| {
            let touched = lock_value(&host.touched);
            crate::file_index::rank(&paths, query, &touched, MENTION_LIMIT)
        });
        Some(Self {
            range,
            query: query.to_owned(),
            matches,
            truncated: host.files.truncated(),
        })
    }
}

fn mention_rows(
    menu: &Mentions,
    selected: usize,
    theme: &Theme,
    depth: ColorDepth,
    room: usize,
) -> Vec<String> {
    let dim = theme.sgr(Slot::Dim, depth);
    let Some(matches) = &menu.matches else {
        return vec![styled(&dim, "  indexing files...")];
    };
    if matches.is_empty() {
        return vec![styled(&dim, &format!("  no file matches @{}", menu.query))];
    }
    let paths = crate::path_completion::Paths {
        range: menu.range.clone(),
        matches: matches.clone(),
    };
    let mut rows = path_completion_rows(&paths, selected, theme, depth, room);
    if menu.truncated && rows.len() < room {
        rows.push(styled(
            &dim,
            &format!("  index stopped at {} files", crate::file_index::INDEX_CAP),
        ));
    }
    rows
}

/// The text a chosen path becomes. A directory keeps the menu open on its
/// children, so no space follows it.
fn mention_text(path: &str) -> String {
    let body = if path.contains(' ') {
        format!("'{}'", path.replace('\'', "'\\''"))
    } else {
        path.to_owned()
    };
    if path.ends_with('/') {
        format!("@{body}")
    } else {
        format!("@{body} ")
    }
}

/// Keys while the `@` menu is open; returns whether the key was used.
///
/// Escape closes the menu over the draft it was pressed on, which is kept.
fn mention_key(
    key: KeyAction,
    reader: &mut rune_term::input::KeyReader,
    menu: &Mentions,
    selected: &mut usize,
    dismissed: &mut Option<String>,
) -> bool {
    let count = menu.matches.as_ref().map_or(0, Vec::len);
    match key {
        KeyAction::Up => {
            *selected = selected.saturating_sub(1);
            true
        }
        KeyAction::Down => {
            *selected = selected.saturating_add(1).min(count.saturating_sub(1));
            true
        }
        KeyAction::Submit | KeyAction::Complete => {
            let Some(chosen) = menu.matches.as_ref().and_then(|paths| paths.get(*selected)) else {
                // Enter with nothing to choose sends the draft as typed.
                return key == KeyAction::Complete;
            };
            reader.complete_path(menu.range.clone(), &mention_text(chosen));
            *selected = 0;
            true
        }
        KeyAction::Escape => {
            *dismissed = Some(reader.line().to_owned());
            *selected = 0;
            true
        }
        _ => false,
    }
}

/// Lines of one file a mention may attach.
const MAX_MENTION_LINES: usize = 400;

/// Bytes of one file a mention reads to find its lines.
const MAX_MENTION_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// Splits `path#12`, `path#12-40` or `path#12-` into the path and its line
/// range, first line and optional last line, counted from one. A suffix that
/// is not a range is part of the path.
fn split_line_range(mention: &str) -> (&str, Option<(usize, Option<usize>)>) {
    let Some((path, suffix)) = mention.rsplit_once('#') else {
        return (mention, None);
    };
    let (first, last) = match suffix.split_once('-') {
        Some((first, "")) => (first, None),
        Some((first, last)) => (first, Some(last)),
        None => (suffix, Some(suffix)),
    };
    let parse = |text: &str| text.parse::<usize>().ok().filter(|line| *line > 0);
    match (parse(first), last.map(parse)) {
        (Some(first), None) => (path, Some((first, None))),
        (Some(first), Some(Some(last))) if last >= first => (path, Some((first, Some(last)))),
        _ => (mention, None),
    }
}

/// The lines a mention names, as a block that rides on the next prompt, or
/// `None` when the path is outside the workspace, unreadable or the range is
/// past its end.
fn line_range_block(
    workspace: &Utf8Path,
    path: &str,
    (first, last): (usize, Option<usize>),
) -> Option<String> {
    use std::io::Read as _;
    let relative = Utf8Path::new(path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|part| matches!(part, camino::Utf8Component::ParentDir))
    {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(workspace.join(relative))
        .ok()?
        .take(MAX_MENTION_FILE_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    if first > lines.len() {
        return None;
    }
    let end = last.unwrap_or(lines.len()).min(lines.len());
    let shown_end = end.min(first.saturating_add(MAX_MENTION_LINES).saturating_sub(1));
    let mut block = format!("The user attached lines {first} to {shown_end} of {path}:\n```\n");
    for (number, line) in lines
        .iter()
        .enumerate()
        .take(shown_end)
        .skip(first.saturating_sub(1))
    {
        let _ = writeln!(block, "{:>5}  {line}", number.saturating_add(1));
    }
    block.push_str("```");
    if shown_end < end {
        let _ = write!(
            block,
            "\n(lines {} to {end} were left out; read the file for them)",
            shown_end.saturating_add(1)
        );
    }
    Some(block)
}

/// Every path mentioned with `@` at a word start, unquoted.
fn mentions(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut rest = text;
    let mut at_start = true;
    while let Some(ch) = rest.chars().next() {
        let width = ch.len_utf8();
        if ch == '@' && at_start {
            let token = rest.get(width..).unwrap_or_default();
            let (path, used) = if let Some(quoted) = token.strip_prefix('\'') {
                let close = quoted.find('\'').unwrap_or(quoted.len());
                (
                    quoted.get(..close).unwrap_or_default(),
                    close.saturating_add(2),
                )
            } else {
                let end = token.find(char::is_whitespace).unwrap_or(token.len());
                (token.get(..end).unwrap_or_default(), end)
            };
            if !path.is_empty() {
                found.push(path.to_owned());
            }
            rest = token.get(used.min(token.len())..).unwrap_or_default();
            at_start = false;
            continue;
        }
        at_start = ch.is_whitespace();
        rest = rest.get(width..).unwrap_or_default();
    }
    found
}

/// The workspace-relative form of a path a tool or a mention named.
fn workspace_relative(workspace: &Utf8Path, raw: &str) -> Option<String> {
    let path = Utf8Path::new(raw);
    let relative = if path.is_absolute() {
        path.strip_prefix(workspace).ok()?
    } else {
        path
    };
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            camino::Utf8Component::Normal(part) => parts.push(part),
            camino::Utf8Component::CurDir => {}
            _ => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    let mut joined = parts.join("/");
    if raw.ends_with('/') {
        joined.push('/');
    }
    Some(joined)
}

/// What a key pressed at the idle prompt leads to.
enum Idle {
    /// Keep reading keys.
    Stay,
    /// Leave the session.
    Leave,
    /// Hand this input to the session.
    Submit(Input),
}

/// Applies one key read at the idle prompt.
///
/// `selected` is the highlighted completion row, and `rows` are the rows drawn
/// for the completions, empty when none are open.
/// Key gestures of the idle prompt that span presses, and what a key left for
/// the caller to keep or show.
#[derive(Default)]
struct IdleGestures {
    /// Control-C presses on an empty draft; a second inside the window leaves.
    interrupts: rune_term::shell::Interrupts,
    /// A draft the key cleared, for the host to keep.
    cleared: Option<String>,
    /// A hint for the activity line.
    hint: Option<&'static str>,
    /// When an Escape on an empty draft armed the rewind.
    escape: Option<std::time::Instant>,
}

fn idle_key(
    commands: &[CommandCandidate<'_>],
    key: KeyAction,
    reader: &mut rune_term::input::KeyReader,
    selected: &mut usize,
    rows: &[String],
    recall: &[String],
    gestures: &mut IdleGestures,
) -> Idle {
    if key != KeyAction::Cancel {
        gestures.interrupts.clear();
    }
    if key != KeyAction::Escape {
        gestures.escape = None;
    }
    match key {
        KeyAction::Suspend
        | KeyAction::CycleReasoning
        | KeyAction::ModeCycle
        | KeyAction::TogglePlan
        | KeyAction::EffortCycle
        | KeyAction::ModelCycle
        | KeyAction::Help
        | KeyAction::PasteImage
        | KeyAction::ExpandChip
        | KeyAction::PullQueued
        | KeyAction::Agents
        | KeyAction::Queue => Idle::Stay,
        KeyAction::Submit => {
            // Enter takes the highlighted completion when the list is open
            // and the command is not yet complete, so a half-typed name is
            // never run. Once the name is complete, Enter runs it.
            if let Some(chosen) = open_completion(commands, reader.line(), rows, *selected)
                && chosen.name != reader.line().trim_start_matches('/')
            {
                reader.replace(&format!("/{}", chosen.name));
                *selected = 0;
                return Idle::Stay;
            }
            let text = reader.expanded_line().trim().to_owned();
            reader.clear();
            if text.is_empty() {
                return Idle::Stay;
            }
            Idle::Submit(Input::parse(&text))
        }
        // An empty line is the only thing there is to leave behind, so
        // interrupting it means leaving the session.
        KeyAction::Interrupt => Idle::Leave,
        // Escape only clears the line, keeping it for Up. A turn that ends
        // between two presses hands the second to this prompt, where leaving
        // would end the session the user only meant to stop a turn in.
        // Two presses on an empty draft with no menu open rewind.
        KeyAction::Escape if reader.line().is_empty() && rows.is_empty() => {
            let armed = gestures
                .escape
                .take()
                .is_some_and(|at| at.elapsed() <= rune_term::shell::ESCAPE_CANCEL_WINDOW);
            *selected = 0;
            if armed {
                return Idle::Submit(Input::Command {
                    name: "rewind".to_owned(),
                    arguments: String::new(),
                });
            }
            gestures.escape = Some(std::time::Instant::now());
            Idle::Stay
        }
        KeyAction::Escape => {
            gestures.escape = None;
            if !reader.line().is_empty() {
                gestures.cleared = Some(reader.expanded_line());
            }
            reader.clear();
            *selected = 0;
            Idle::Stay
        }
        KeyAction::Cancel => {
            // Control-C on a partly typed line abandons the line rather
            // than the session, matching what the key does elsewhere. On an
            // empty line only a second press inside the window leaves.
            if reader.line().is_empty() {
                if gestures.interrupts.record() {
                    return Idle::Leave;
                }
                gestures.hint = Some("ctrl-c again to quit");
                return Idle::Stay;
            }
            gestures.interrupts.clear();
            gestures.cleared = Some(reader.expanded_line());
            reader.clear();
            *selected = 0;
            Idle::Stay
        }
        response @ (KeyAction::Up | KeyAction::Down) => {
            // The dropdown owns the arrows while it is open. The bound is
            // the number of matches, not the number of rows drawn: the rows
            // include a position line, so clamping on them would strand
            // every command past the first window.
            let matches = completion_matches(commands, reader.line());
            if matches > 0 {
                *selected = if response == KeyAction::Up {
                    selected.saturating_sub(1)
                } else {
                    selected.saturating_add(1).min(matches.saturating_sub(1))
                };
            } else if response == KeyAction::Up {
                reader.recall_previous(recall);
            } else {
                reader.recall_next(recall);
            }
            Idle::Stay
        }
        // Tab completes the highlighted command, which is what every other
        // shell does and what a reader reaches for first.
        KeyAction::Complete => {
            if let Some(chosen) = open_completion(commands, reader.line(), rows, *selected) {
                reader.replace(&format!("/{}", chosen.name));
                *selected = 0;
            }
            Idle::Stay
        }
        KeyAction::Transcript | KeyAction::ExternalEditor | KeyAction::HistorySearch => Idle::Stay,
        KeyAction::Ignored => {
            // Typing narrows the list, so the highlight returns to the top
            // rather than pointing at a row that may no longer exist.
            *selected = 0;
            Idle::Stay
        }
    }
}

/// Returns the command the dropdown is offering, when it is open.
///
/// The rows are already rendered, so the count comes from the table rather than
/// from the text of a row: a row carries styling and a description, and parsing
/// either back out would be the wrong way round.
fn open_completion<'a>(
    commands: &[CommandCandidate<'a>],
    line: &str,
    rows: &[String],
    selected: usize,
) -> Option<CommandCandidate<'a>> {
    if rows.is_empty() {
        return None;
    }
    let matches = matching_commands(commands, line);
    matches.get(selected).copied()
}

/// Draws the prompt row, with any rows that belong below it.
///
/// The visible draft scrolls with the caret so the terminal's cursor is where
/// the next character will go.
fn draw_prompt(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    menu: &[String],
    marker: &str,
    notice: Option<&str>,
) -> Result<()> {
    // A size that settled is applied before the draft is wrapped for it.
    host.refresh_size();
    sync_layout(reader, host, marker);
    let mut sink = out
        .lock()
        .map_err(|_| RuneError::new(ErrorCode::Internal, "the output lock was poisoned"))?;
    let (rows, caret) = transcript::render_draft_at(
        marker,
        reader.line(),
        reader.column(),
        usize::from(host.width()),
    );
    let ui = (!menu.is_empty()).then_some(UiState::Menu);
    let painted = host.paint_in(ui, &[], notice, &rows, &[], menu, caret, false)?;
    if !painted.is_empty() {
        sink.write_all(&painted)?;
        sink.flush()?;
    }
    Ok(())
}

/// Waits for a key, or until a size that has not settled yet settles, when
/// it returns `None` so the caller draws at the new size.
fn next_key(reader: &mut rune_term::input::KeyReader, host: &SessionHost) -> Option<KeyAction> {
    match host.resize_wait() {
        Some(wait) => reader.poll_key(wait),
        None => Some(reader.read_key()),
    }
}

/// Pauses the process for the terminal's suspend key: the live region is
/// cleared so the shell gets a clean screen, and the first frame after the
/// process resumes repaints everything.
fn suspend_session(host: &SessionHost, out: &LiveSink) -> Result<()> {
    let cleared = host.clear_region()?;
    if !cleared.is_empty() {
        let mut sink = out
            .lock()
            .map_err(|_| RuneError::new(ErrorCode::Internal, "the output lock was poisoned"))?;
        sink.write_all(&cleared)?;
        sink.flush()?;
    }
    rune_term::modes::suspend();
    crate::program_resume::repeat();
    Ok(())
}

/// Asks a yes or no question under the input row.
///
/// `y` answers yes; `n`, Escape, Control-C and Control-D answer no; other
/// keys are ignored. The draft is set aside while the question is open.
fn confirm_choice(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    question: &str,
) -> Result<bool> {
    if !reader.is_active() {
        return Ok(false);
    }
    let hint = [String::from("y yes   n no")];
    reader.with_temporary_line(|answer| {
        loop {
            {
                let mut sink = out.lock().map_err(|_| {
                    RuneError::new(ErrorCode::Internal, "the output lock was poisoned")
                })?;
                let (rows, caret) = transcript::render_draft_at(
                    rune_term::shell::prompt(),
                    "",
                    0,
                    usize::from(host.width()),
                );
                let painted =
                    host.paint_with_menu(&[], Some(question), &rows, &[], &hint, caret, false)?;
                if !painted.is_empty() {
                    sink.write_all(&painted)?;
                    sink.flush()?;
                }
            }
            match answer.read_key() {
                KeyAction::Suspend => suspend_session(host, out)?,
                KeyAction::Ignored
                | KeyAction::CycleReasoning
                | KeyAction::ModeCycle
                | KeyAction::TogglePlan
                | KeyAction::EffortCycle
                | KeyAction::ModelCycle
                | KeyAction::Help
                | KeyAction::PasteImage
                | KeyAction::ExpandChip
                | KeyAction::PullQueued
                | KeyAction::Agents
                | KeyAction::Queue => {
                    let typed = answer.line().to_owned();
                    answer.clear();
                    match typed.as_str() {
                        "y" | "Y" => return Ok(true),
                        "n" | "N" => return Ok(false),
                        _ => {}
                    }
                }
                KeyAction::Escape | KeyAction::Cancel | KeyAction::Interrupt => return Ok(false),
                KeyAction::Submit
                | KeyAction::Up
                | KeyAction::Down
                | KeyAction::Complete
                | KeyAction::Transcript
                | KeyAction::ExternalEditor
                | KeyAction::HistorySearch => {}
            }
        }
    })
}

/// Runs an inline picker and returns the chosen entry.
///
/// The list is drawn under the input line, so the transcript above stays
/// readable while a choice is made. Typing narrows the list, the vertical
/// arrows move the highlight, Enter accepts, and Escape abandons the choice
/// without changing anything. A valid model identifier absent from the list
/// can be typed and accepted verbatim.
///
/// Returns `None` when the user cancelled or asked to leave.
fn run_picker(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    mut picker: rune_term::picker::Picker,
    catalog: &rune_net::catalog::Catalog,
) -> Result<Option<String>> {
    let marker = rune_term::shell::prompt();
    // The draft is set aside whole, so a half-typed prompt is not lost to a
    // look at the list, nor are the pastes and images in it.
    reader.with_temporary_line(|reader| {
        loop {
            let room = host.menu_room();
            let mut below = picker_menu(&mut picker, &host.theme(), host.depth, room);
            let typed = if picker.selected().is_none() {
                match catalog.choose(picker.query()) {
                    rune_net::catalog::ModelChoice::One(id) => Some(id),
                    _ => None,
                }
            } else {
                None
            };
            if let Some(id) = &typed
                && let Some(row) = below.get_mut(usize::from(room >= 4))
            {
                *row = format!("> use {id} (not listed)");
            }
            // With nothing to list, the picker is the place to type a model.
            if picker.is_empty()
                && picker.query().is_empty()
                && let Some(row) = below.get_mut(usize::from(room >= 4))
            {
                "  type a model id".clone_into(row);
            }
            draw_prompt(reader, host, out, &below, marker, None)?;

            let Some(key) = next_key(reader, host) else {
                continue;
            };
            match key {
                KeyAction::Suspend => suspend_session(host, out)?,
                // Tab and Enter both accept: the picker is the only thing on
                // screen, so there is no typed argument for Enter to mean.
                KeyAction::Submit | KeyAction::Complete => {
                    if let Some(choice) = picker.selected().map(str::to_owned).or(typed) {
                        return Ok(Some(choice));
                    }
                }
                KeyAction::Interrupt | KeyAction::Cancel | KeyAction::Escape => return Ok(None),
                // Both branches fall through to the redraw at the top of the loop.
                response @ (KeyAction::Up | KeyAction::Down) => {
                    if response == KeyAction::Up {
                        picker.up();
                    } else {
                        picker.down();
                    }
                }
                KeyAction::Transcript => {
                    view_transcript(reader, host)?;
                }
                KeyAction::ExternalEditor | KeyAction::HistorySearch => {}
                KeyAction::Ignored
                | KeyAction::CycleReasoning
                | KeyAction::ModeCycle
                | KeyAction::TogglePlan
                | KeyAction::EffortCycle
                | KeyAction::ModelCycle
                | KeyAction::Help
                | KeyAction::PasteImage
                | KeyAction::ExpandChip
                | KeyAction::PullQueued
                | KeyAction::Agents
                | KeyAction::Queue => {
                    picker.set_query(reader.line());
                }
            }
        }
    })
}

/// Flattens history for a menu without changing the selected prompt.
fn history_preview(row: &str, ascii: bool) -> String {
    transcript::sanitize(row)
        .replace('\n', if ascii { " / " } else { " ↵ " })
        .replace('\t', " ")
}

/// Searches recorded prompts, restoring a choice without handing it to the
/// session. It opens on this workspace; Ctrl-R switches to every workspace and
/// back, keeping the query.
fn search_prompt_history(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    recall: &[String],
    all: &[String],
) -> Result<()> {
    let chosen = reader.with_temporary_line(|query| -> Result<Option<String>> {
        let mut everywhere = false;
        let mut picker = history_picker(recall, everywhere);
        loop {
            let rows = picker_menu(
                &mut picker,
                &Theme::no_color(),
                ColorDepth::None,
                host.menu_room(),
            )
            .into_iter()
            .map(|row| {
                let preview = history_preview(&row, host.ascii);
                let slot = if row.starts_with("> ") {
                    Slot::Accent
                } else {
                    Slot::Dim
                };
                styled(&host.theme().sgr(slot, host.depth), &preview)
            })
            .collect::<Vec<_>>();
            draw_prompt(query, host, out, &rows, rune_term::shell::prompt(), None)?;
            match query.read_key() {
                KeyAction::Suspend => suspend_session(host, out)?,
                KeyAction::Submit | KeyAction::Complete => {
                    if let Some(prompt) = picker.selected() {
                        return Ok(Some(prompt.to_owned()));
                    }
                }
                KeyAction::Escape | KeyAction::Cancel | KeyAction::Interrupt => return Ok(None),
                KeyAction::Up => {
                    picker.up();
                }
                KeyAction::Down => {
                    picker.down();
                }
                KeyAction::Ignored
                | KeyAction::CycleReasoning
                | KeyAction::ModeCycle
                | KeyAction::TogglePlan
                | KeyAction::EffortCycle
                | KeyAction::ModelCycle
                | KeyAction::Help
                | KeyAction::PasteImage
                | KeyAction::ExpandChip
                | KeyAction::PullQueued
                | KeyAction::Agents
                | KeyAction::Queue => {
                    picker.set_query(query.line());
                }
                KeyAction::HistorySearch => {
                    everywhere = !everywhere;
                    picker = switch_history_scope(&picker, everywhere, recall, all);
                }
                KeyAction::Transcript | KeyAction::ExternalEditor => {}
            }
        }
    })?;
    if let Some(prompt) = chosen {
        reader.restore_prompt(&prompt);
    }
    Ok(())
}

/// Returns the history search title for this workspace or for every workspace.
const fn history_scope(all: bool) -> &'static str {
    if all {
        "prompt history: all workspaces (ctrl-r for this workspace)"
    } else {
        "prompt history: this workspace (ctrl-r for all)"
    }
}

/// Rebuilds a history search for the other scope, keeping its query.
fn switch_history_scope(
    picker: &rune_term::picker::Picker,
    all: bool,
    recall: &[String],
    everywhere: &[String],
) -> rune_term::picker::Picker {
    let mut next = history_picker(if all { everywhere } else { recall }, all);
    next.set_query(picker.query());
    next
}

/// Newest first, with case-insensitive substring matching supplied by the picker.
fn history_picker(prompts: &[String], all: bool) -> rune_term::picker::Picker {
    rune_term::picker::Picker::new(
        history_scope(all),
        prompts.iter().rev().cloned().collect(),
        rune_term::picker::DEFAULT_WINDOW,
    )
}

/// Fits the model menu to the remaining rows before rendering its choices.
fn picker_menu(
    picker: &mut rune_term::picker::Picker,
    theme: &Theme,
    depth: ColorDepth,
    max_rows: usize,
) -> Vec<String> {
    if max_rows == 0 {
        return Vec::new();
    }
    // Keep a choice visible even when the title and key hint cannot fit.
    let decorated = max_rows >= 4;
    let room = max_rows.saturating_sub(if decorated { 2 } else { 0 });
    picker.set_window(menu_window(
        picker.matches().len(),
        rune_term::picker::DEFAULT_WINDOW,
        room,
    ));
    let mut rows = picker.rows(theme, depth);
    rows.truncate(room);
    if decorated {
        rows.insert(0, picker.title().to_owned());
        rows.push(rune_term::picker::Picker::hint().to_owned());
    }
    rows
}

/// Reports the manual compaction plan without changing the conversation.
fn preview_compaction(
    host: &SessionHost,
    history: &History,
    sink: &mut LockedSink,
) -> Result<Step> {
    let (summarized, retained) = rune_agent::compaction::plan(history, &host.limits)
        .map_or((0, history.len()), |plan| {
            (plan.removed_turns, plan.kept_turns)
        });
    report(
        host,
        sink,
        &format!(
            "compaction preview (history unchanged)\n{summarized} record(s) would be summarized\n{retained} record(s) retained verbatim"
        ),
    )
}

/// Summarizes older turns and installs the summary.
///
/// The summary is produced by the model, because nothing else can compress a
/// conversation without discarding what makes it useful. When the request fails
/// the history is left exactly as it was, so a failed compaction costs nothing
/// but the attempt. It runs as a turn does, so the same keys stop it.
fn compact_history(
    host: &SessionHost,
    history: &mut History,
    sink: &mut LockedSink,
    reader: &mut rune_term::input::KeyReader,
    gesture: &mut rune_term::shell::EscapeGesture,
    line_input: Option<&mut dyn InputSource>,
) -> Result<Step> {
    let Some(plan) = rune_agent::compaction::plan_for(history, &host.limits, host.dialect.as_ref())
    else {
        return report(
            host,
            sink,
            "nothing to compact: the conversation is short enough to leave as it is",
        );
    };

    if lock_value(&host.endpoint).offline {
        return report(
            host,
            sink,
            "cannot compact while outbound requests are disabled",
        );
    }

    if let Err(err) = host.check_spend() {
        return report(host, sink, &error_note(&err));
    }

    let work = |taken: &mut History| {
        compact_session(host, taken, &plan, &rune_net::transport::agent(), true)
    };
    let steered = if let Some(input) = line_input {
        run_accessible(history, host, input, work)
    } else {
        if reader.is_active() {
            host.draw_notice("compacting the conversation; esc stops it");
        }
        run_steerable(history, host, reader, gesture, None, work)
    };
    host.clear_events();
    let said = match steered.outcome {
        Ok(done) => {
            let removed = done.removed_turns;
            // The meter keeps the largest reading, so without a reset it would
            // go on showing the size of the conversation before compaction;
            // `context_replaced` cleared it.
            if let Err(err) = host.estimate_context(history) {
                host.draw_notice(&format!("context size was not estimated: {err}"));
            }
            format!(
                "compacted {removed} earlier turn(s); {} turn(s) remain; originals: rune session {} --record all",
                history.len(),
                host.session_id_name()
            )
        }
        Err(err) if err.code() == ErrorCode::Cancelled => {
            "compaction stopped; the conversation is as it was".to_owned()
        }
        Err(err) => err.message().to_owned(),
    };
    let mut lines: Vec<String> = steered.diagnostic.into_iter().collect();
    lines.extend(output_lines(said.as_bytes()));
    flush_lines(host, sink, &lines)?;
    close_turn(
        host,
        sink,
        reader,
        &[],
        None,
        &steered.unsent,
        steered.interrupted || steered.failed,
    )?;
    Ok(Step::Continue)
}

/// Estimates the actual dialect body, including instructions and tool schemas.
fn request_estimate(
    host: &SessionHost,
    plan: &rune_net::provider::RequestPlan,
    anchor: Option<&rune_agent::tokens::Anchor>,
) -> Result<rune_agent::tokens::Estimate> {
    rune_agent::compaction::request_estimate(
        host.dialect.as_ref(),
        plan,
        rune_agent::compaction::Window(
            host.context_limit
                .load(std::sync::atomic::Ordering::Relaxed),
        ),
        anchor,
    )
}

/// Keeps the turns a manual compaction removes in the session's archive.
struct RecorderArchive<'a>(&'a Mutex<Recorder>);

impl rune_agent::compaction::Archive for RecorderArchive<'_> {
    fn archive(&self, removed: &[rune_agent::history::Turn]) -> Result<()> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .archive_messages(removed)
    }
}

/// Runs the shared summarizer for this session, archiving the removed turns
/// first when `archive` is set, and records what it did.
fn compact_session(
    host: &SessionHost,
    history: &mut History,
    plan: &rune_agent::compaction::Plan,
    client: &dyn rune_net::fetch::Fetch,
    archive: bool,
) -> Result<rune_agent::compaction::CompactionReport> {
    let recorder = if archive {
        Some(host.recorder.as_ref().ok_or_else(|| {
            RuneError::new(
                ErrorCode::InvalidState,
                "manual compaction requires a session archive",
            )
        })?)
    } else {
        None
    };
    let archive = recorder.map(|recorder| RecorderArchive(recorder));
    let archive: Option<&dyn rune_agent::compaction::Archive> = archive
        .as_ref()
        .map(|archive| -> &dyn rune_agent::compaction::Archive { archive });
    let report = rune_agent::compaction::compact(history, plan, host, client, archive, &|| {
        host.cancellation.is_cancelled()
    })?;
    host.context_replaced(&report, None);
    Ok(report)
}

/// Runs a session's `session_end` hooks when it is dropped.
struct SessionEnd<'a> {
    host: &'a SessionHost,
    /// `None` when the session goes on after this.
    reason: Option<&'static str>,
}

impl Drop for SessionEnd<'_> {
    fn drop(&mut self) {
        if let Some(reason) = self.reason {
            self.host.end_session(reason);
        }
    }
}

/// Commits one line of command output through the renderer.
fn report(host: &SessionHost, sink: &mut LockedSink, line: &str) -> Result<Step> {
    flush_lines(host, sink, &output_lines(line.as_bytes()))?;
    Ok(Step::Continue)
}

/// Puts back what the session changed and reports each file.
///
/// A file that could not be restored is reported and the rest are still
/// attempted, because leaving the user with half their files back and no
/// explanation is worse than a partial undo they can see.
fn report_undo(host: &SessionHost, sink: &mut LockedSink, ask: RestoreAsk) -> Result<()> {
    if let Some(lines) = host.checkpoint_restore(ask, false) {
        flush_lines(host, sink, &lines)?;
        return Ok(());
    }
    if matches!(ask, RestoreAsk::Redo | RestoreAsk::RedoConfirm) {
        flush_lines(host, sink, &["nothing to redo".to_owned()])?;
        return Ok(());
    }
    if !host.can_undo() {
        flush_lines(
            host,
            sink,
            &["nothing to undo: this session has not changed any file".to_owned()],
        )?;
        return Ok(());
    }
    match host.undo() {
        Ok(lines) => flush_lines(host, sink, &lines)?,
        Err(err) => {
            let mut lines = vec![err.to_string()];
            if let Some(hint) = err.hint() {
                lines.push(format!("hint: {hint}"));
            }
            flush_lines(host, sink, &lines)?;
        }
    }
    Ok(())
}

/// The refusal for a restore whose turn has no checkpoint.
fn no_checkpoint(turn: u64) -> RuneError {
    RuneError::new(
        ErrorCode::NotFound,
        format!("no checkpoint for turn {turn} in this session"),
    )
}

/// A unified diff in the direction undo applies, with three context lines.
///
/// One hunk covers the changed region. Common leading and trailing lines are
/// kept as context, so work is linear even for large, unrelated file contents.
fn undo_diff(path: &Utf8Path, current: Option<&[u8]>, original: Option<&[u8]>) -> Vec<String> {
    if current == original {
        return vec!["no byte changes".to_owned()];
    }
    let old_label = current.map_or_else(|| "/dev/null".to_owned(), |_| path.to_string());
    let new_label = original.map_or_else(|| "/dev/null".to_owned(), |_| path.to_string());
    let mut lines = vec![format!("--- {old_label}"), format!("+++ {new_label}")];
    let old_bytes = current.unwrap_or_default();
    let new_bytes = original.unwrap_or_default();
    let text = std::str::from_utf8(old_bytes)
        .ok()
        .zip(std::str::from_utf8(new_bytes).ok());
    let Some((old, new)) = text.filter(|_| !old_bytes.contains(&0) && !new_bytes.contains(&0))
    else {
        lines.push(format!(
            "binary contents differ ({} -> {} bytes)",
            old_bytes.len(),
            new_bytes.len()
        ));
        return lines;
    };
    let old: Vec<_> = old.split_inclusive('\n').collect();
    let new: Vec<_> = new.split_inclusive('\n').collect();
    let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let start = prefix.saturating_sub(3);
    let context_end = suffix.min(3);
    let old_end = old.len().saturating_sub(suffix);
    let new_end = new.len().saturating_sub(suffix);
    let old_hunk_end = old_end.saturating_add(context_end);
    let new_hunk_end = new_end.saturating_add(context_end);
    let old_count = old_hunk_end.saturating_sub(start);
    let new_count = new_hunk_end.saturating_sub(start);
    lines.push(format!(
        "@@ -{},{} +{},{} @@",
        if old_count == 0 {
            start
        } else {
            start.saturating_add(1)
        },
        old_count,
        if new_count == 0 {
            start
        } else {
            start.saturating_add(1)
        },
        new_count,
    ));
    for (marker, body) in [
        (' ', &old[start..prefix]),
        ('-', &old[prefix..old_end]),
        ('+', &new[prefix..new_end]),
        (' ', &old[old_end..old_hunk_end]),
    ] {
        for line in body {
            lines.push(format!(
                "{marker}{}",
                line.strip_suffix('\n').unwrap_or(line)
            ));
            if !line.ends_with('\n') {
                lines.push("\\ No newline at end of file".to_owned());
            }
        }
    }
    lines
}

/// Returns the model's most recent reply, as plain text.
///
/// Read from the conversation rather than from the screen: what is on screen has
/// been wrapped, indented, and styled, so copying it would paste back the
/// renderer's layout rather than what the model said.
#[must_use]
fn last_reply(history: &History) -> Option<String> {
    history
        .turns()
        .iter()
        .rev()
        .find(|turn| turn.role == rune_net::message::Role::Assistant)
        .map(|turn| {
            // Only text parts are copied. A tool call carries arguments the user
            // did not write and cannot use, so including it would paste JSON
            // into whatever they are working on.
            turn.parts
                .iter()
                .filter_map(|part| match part {
                    rune_net::message::ContentPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<&str>>()
                .join("")
        })
        .filter(|reply| !reply.trim().is_empty())
}

/// What `/copy` takes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CopyRequest {
    /// The last reply.
    Reply,
    /// A fenced code block of the last reply: the last one, or the n-th.
    Code(Option<usize>),
    /// The whole conversation as Markdown.
    All,
}

/// The usage line of `/copy`.
const COPY_USAGE: &str = "usage: /copy [code [n]|all]";

/// Reads `/copy`'s arguments.
fn parse_copy(arguments: &str) -> Option<CopyRequest> {
    let words: Vec<&str> = arguments.split_whitespace().collect();
    match words.as_slice() {
        [] => Some(CopyRequest::Reply),
        ["all"] => Some(CopyRequest::All),
        ["code"] => Some(CopyRequest::Code(None)),
        ["code", number] => number
            .parse::<usize>()
            .ok()
            .filter(|number| *number > 0)
            .map(|number| CopyRequest::Code(Some(number))),
        _ => None,
    }
}

/// The bodies of the fenced code blocks in `text`, in order. A fence is three
/// or more backticks or tildes; it closes on the same character repeated at
/// least as often. An unclosed block runs to the end.
fn code_blocks(text: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut open: Option<(char, usize, Vec<&str>)> = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        let fence = trimmed
            .chars()
            .next()
            .filter(|ch| matches!(ch, '`' | '~'))
            .map(|ch| (ch, trimmed.chars().take_while(|next| *next == ch).count()))
            .filter(|(_, count)| *count >= 3);
        match (&mut open, fence) {
            (None, Some((ch, count))) => open = Some((ch, count, Vec::new())),
            (Some((ch, count, body)), Some((close, length)))
                if close == *ch
                    && length >= *count
                    && trimmed.trim_start_matches(close).trim().is_empty() =>
            {
                blocks.push(body.join("\n"));
                open = None;
            }
            (Some((_, _, body)), _) => body.push(line),
            (None, None) => {}
        }
    }
    if let Some((_, _, body)) = open {
        blocks.push(body.join("\n"));
    }
    blocks
}

/// The conversation for a `/copy` that does not take it.
fn no_conversation() -> Result<String> {
    Ok(String::new())
}

/// Runs `/copy`: picks the text, copies it and says how, or why not.
fn copy_command(
    host: &SessionHost,
    arguments: &str,
    reply: Option<String>,
    conversation: impl FnOnce() -> Result<String>,
) -> String {
    let Some(request) = parse_copy(arguments) else {
        return COPY_USAGE.to_owned();
    };
    let text = match request {
        CopyRequest::All => match conversation() {
            Ok(text) => text,
            Err(err) => return error_note(&err),
        },
        CopyRequest::Reply | CopyRequest::Code(_) => {
            let Some(reply) = reply else {
                return "there is no reply to copy yet".to_owned();
            };
            match request {
                CopyRequest::Code(which) => {
                    let blocks = code_blocks(&reply);
                    let chosen = match which {
                        None => blocks.last(),
                        Some(number) => blocks.get(number.saturating_sub(1)),
                    };
                    match chosen {
                        Some(block) => block.clone(),
                        None if blocks.is_empty() => {
                            return "the last reply has no code block".to_owned();
                        }
                        None => {
                            return format!("the last reply has {} code block(s)", blocks.len());
                        }
                    }
                }
                _ => reply,
            }
        }
    };
    match crate::clipboard::copy(&text, &host.caps, &mut |bytes| host.show(bytes)) {
        Ok(path) => format!(
            "copied {} characters via {}",
            text.chars().count(),
            path.label()
        ),
        Err(err) => error_note(&err),
    }
}

/// The part of a call's arguments a one-line summary names.
pub(crate) fn call_subject(arguments: &str) -> String {
    let value: serde_json::Value = serde_json::from_str(arguments).unwrap_or_default();
    ["path", "command", "pattern", "url", "query", "source"]
        .iter()
        .find_map(|key| value.get(*key).and_then(serde_json::Value::as_str))
        .unwrap_or_default()
        .to_owned()
}

/// The conversation as Markdown: `# {title}`, then a `## You` or `## Rune`
/// section per message. Each tool call is one line under the reply that
/// made it, with the first line of its result; reasoning is left out.
fn export_markdown(
    title: Option<&str>,
    session_id: &str,
    turns: &[rune_agent::history::Turn],
) -> String {
    use rune_net::message::{ContentPart, Role};
    let mut results: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for turn in turns {
        for part in &turn.parts {
            if let ContentPart::ToolResult { id, content, .. } = part {
                let first = content
                    .lines()
                    .find(|line| !line.trim().is_empty())
                    .unwrap_or_default();
                let first: String = first.chars().take(120).collect();
                results.insert(id.to_string(), first);
            }
        }
    }
    let mut out = format!(
        "# {}\n",
        title.map_or_else(|| format!("Rune session {session_id}"), str::to_owned)
    );
    for turn in turns {
        match turn.role {
            Role::User => {
                let text: String = turn
                    .parts
                    .iter()
                    .filter_map(|part| match part {
                        ContentPart::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                if !text.trim().is_empty() {
                    let _ = write!(out, "\n## You\n\n{}\n", text.trim_end());
                }
            }
            Role::Assistant => {
                let _ = write!(out, "\n## Rune\n\n");
                for part in &turn.parts {
                    match part {
                        ContentPart::Text { text } if !text.trim().is_empty() => {
                            let _ = writeln!(out, "{}\n", text.trim_end());
                        }
                        ContentPart::ToolCall {
                            id,
                            name,
                            arguments,
                        } => {
                            let subject = call_subject(arguments);
                            let result = results.get(&id.to_string()).cloned().unwrap_or_default();
                            let line = [name.as_str(), subject.as_str()]
                                .iter()
                                .filter(|part| !part.is_empty())
                                .copied()
                                .collect::<Vec<_>>()
                                .join(" ");
                            let _ = writeln!(out, "- {line}: {result}");
                        }
                        _ => {}
                    }
                }
            }
            Role::System | Role::Tool => {}
        }
    }
    out
}

/// What `/export` writes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ExportFormat {
    /// The conversation as Markdown.
    Markdown,
    /// The event log as JSON lines.
    Jsonl,
    /// The session as one self-contained HTML page.
    Html,
}

/// Runs `/export [html] [path] [--json | --html]`: writes the conversation as
/// Markdown, the event log as JSON lines, or the session as one HTML page, to
/// a new file in the workspace. A path ending in `.html` also picks HTML.
fn export_command(
    arguments: &str,
    workspace: &Utf8Path,
    session_id: &str,
    saved: impl FnOnce(ExportFormat) -> Result<Vec<u8>>,
) -> String {
    const USAGE: &str = "usage: /export [html] [path] [--json | --html]";
    let mut format = None;
    let mut named = None;
    for (index, word) in arguments.split_whitespace().enumerate() {
        let chosen = match word {
            "--json" => Some(ExportFormat::Jsonl),
            "--html" => Some(ExportFormat::Html),
            "html" if index == 0 => Some(ExportFormat::Html),
            _ => None,
        };
        match chosen {
            Some(chosen) if format.is_none_or(|format| format == chosen) => format = Some(chosen),
            Some(_) => return USAGE.to_owned(),
            None if named.is_none() => named = Some(word),
            None => return USAGE.to_owned(),
        }
    }
    let format = format.unwrap_or_else(|| {
        let html = named.is_some_and(|name| {
            Utf8Path::new(name)
                .extension()
                .is_some_and(|extension| matches!(extension, "html" | "htm"))
        });
        if html {
            ExportFormat::Html
        } else {
            ExportFormat::Markdown
        }
    });
    let extension = match format {
        ExportFormat::Markdown => "md",
        ExportFormat::Jsonl => "jsonl",
        ExportFormat::Html => "html",
    };
    let path = named.map_or_else(
        || workspace.join(format!("rune-session-{session_id}.{extension}")),
        |name| {
            let name = Utf8Path::new(name);
            if name.is_absolute() {
                name.to_path_buf()
            } else {
                workspace.join(name)
            }
        },
    );
    // Named as the user would type it: relative inside the workspace.
    let shown = path
        .strip_prefix(workspace)
        .map_or_else(|_| path.to_string(), ToString::to_string);
    if path.exists() {
        return format!("{shown} exists; name another file");
    }
    let bytes = match saved(format) {
        Ok(bytes) => bytes,
        Err(err) => return error_note(&err),
    };
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .and_then(|mut file| {
            use std::io::Write as _;
            file.write_all(&bytes)
        });
    match written {
        Ok(()) => format!("wrote {shown} ({} bytes)", bytes.len()),
        Err(err) => format!("could not write {shown}: {err}"),
    }
}

/// The changes this session's file tools made, one viewer entry per file:
/// `--- a/{path}` and `+++ b/{path}` (or `/dev/null`), then the hunks with
/// line numbers. Limited to paths at or under `under` when given.
fn diff_entries(
    host: &SessionHost,
    under: Option<&str>,
) -> std::result::Result<Vec<Entry>, String> {
    let workspace = host.context.workspace().to_owned();
    let limit = under.map(|path| {
        let path = Utf8Path::new(path.trim_end_matches('/'));
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            workspace.join(path)
        }
    });
    let originals = lock_value(&host.undo).clone();
    let mut entries = Vec::new();
    for (path, original) in &originals {
        if limit.as_ref().is_some_and(|limit| !path.starts_with(limit)) {
            continue;
        }
        let current = std::fs::read(path).ok();
        if current == *original {
            continue;
        }
        let shown = path.strip_prefix(&workspace).map_or_else(
            |_| path.to_string(),
            |relative| relative.as_str().replace('\\', "/"),
        );
        let old_label = original
            .as_ref()
            .map_or_else(|| "/dev/null".to_owned(), |_| format!("a/{shown}"));
        let new_label = current
            .as_ref()
            .map_or_else(|| "/dev/null".to_owned(), |_| format!("b/{shown}"));
        let old = original.as_deref().unwrap_or_default();
        let new = current.as_deref().unwrap_or_default();
        let text = std::str::from_utf8(old)
            .ok()
            .zip(std::str::from_utf8(new).ok())
            .filter(|_| !old.contains(&0) && !new.contains(&0));
        let body = match text {
            Some((old, new)) => rune_term::diff::render(
                &rune_term::diff::hunks(old, new, 1),
                &rune_term::diff::DiffStyle::plain(),
                None,
                usize::from(host.width()),
                host.ascii,
            )
            .join("\n"),
            None => format!("binary file {shown} changed"),
        };
        entries.push(Entry::notice(format!(
            "--- {old_label}\n+++ {new_label}\n{body}"
        )));
    }
    if entries.is_empty() {
        return Err(under.map_or_else(
            || "no changes in this session".to_owned(),
            |path| format!("no changes under {path}"),
        ));
    }
    Ok(entries)
}

/// How many completions are shown at once.
///
/// A short window keeps the list from swallowing the screen: a bare slash
/// matches every command, and drawing all of them would push the transcript
/// away for a list a reader only ever takes the top few rows of.
pub const COMPLETION_WINDOW: usize = 6;

/// Returns the range of matches on screen for a selection.
///
/// The window scrolls only once the selection reaches its edge and then follows
/// the selection, so growing the selection moves the highlight down a fixed
/// screen until the window has to move, rather than the list jumping on every
/// key.
#[must_use]
pub fn completion_window(count: usize, selected: usize, window: usize) -> std::ops::Range<usize> {
    if window == 0 {
        return 0..0;
    }
    if count <= window {
        return 0..count;
    }
    // The last screenful is the floor, so the list can scroll to its end.
    let last_start = count.saturating_sub(window);
    let selected = selected.min(count.saturating_sub(1));
    // Start far enough back that the selection sits on the last row of the
    // window once it has moved past the first screenful.
    let start = selected
        .saturating_add(1)
        .saturating_sub(window)
        .min(last_start);
    start..start.saturating_add(window)
}

/// Leaves a row for the position indicator whenever a long list has room.
fn menu_window(count: usize, maximum: usize, room: usize) -> usize {
    let window = maximum.min(room);
    let position_row = usize::from(count > window && room > 1);
    window.min(room.saturating_sub(position_row))
}

/// A borrowed view of a builtin or discovered command for the idle menu.
#[derive(Clone, Copy, Debug)]
struct CommandCandidate<'a> {
    name: &'a str,
    arguments: &'a str,
    summary: &'a str,
}

/// Keeps builtin order and appends discovered commands in discovery order.
/// Builtins take precedence in the dispatcher, so do not offer their names twice.
fn command_candidates(custom: &[rune_context::commands::Command]) -> Vec<CommandCandidate<'_>> {
    rune_term::commands::BUILTINS
        .iter()
        .map(|command| CommandCandidate {
            name: command.name,
            arguments: command.arguments,
            summary: command.summary,
        })
        .chain(
            custom
                .iter()
                .filter(|command| rune_term::commands::find(&command.name).is_none())
                .map(|command| CommandCandidate {
                    name: &command.name,
                    arguments: command.argument_hint.as_deref().unwrap_or_default(),
                    summary: &command.description,
                }),
        )
        .collect()
}

/// Rendering, navigation and acceptance all use the same matches: prefix
/// matches first, then names holding the typed characters in order.
fn matching_commands<'a>(
    commands: &[CommandCandidate<'a>],
    line: &str,
) -> Vec<CommandCandidate<'a>> {
    let Some(word) = slash_word(line) else {
        return Vec::new();
    };
    let names: Vec<&str> = commands.iter().map(|command| command.name).collect();
    rune_term::commands::fuzzy_rank(word, &names)
        .into_iter()
        .filter_map(|index| commands.get(index).copied())
        .collect()
}

/// Returns the rows showing what can be typed next.
///
/// Drawn while a slash command is being typed, from the builtins and discovered
/// commands also used by help and the dispatcher.
/// The row under the cursor is marked and coloured; every row carries the line
/// that describes the command, which is what makes the list usable without
/// trying each name.
///
/// Only a window of the matches is drawn, and a row saying how far through the
/// list the window is sits under it, so a reader can tell a short list from the
/// top of a long one.
///
/// Returns an empty list when the line is not a command being typed, so a
/// caller can pass every keystroke without checking first.
fn completion_rows(
    commands: &[CommandCandidate<'_>],
    line: &str,
    selected: usize,
    theme: &Theme,
    depth: ColorDepth,
    max_rows: usize,
) -> Vec<String> {
    if max_rows == 0 {
        return Vec::new();
    }
    let matches = matching_commands(commands, line);
    if matches.is_empty() {
        return Vec::new();
    }

    let accent = theme.sgr(Slot::Accent, depth);
    let dim = theme.sgr(Slot::Dim, depth);
    // Wide enough for every match rather than only the visible ones, so the
    // descriptions do not shift sideways as the window scrolls.
    let width = matches
        .iter()
        .map(|entry| {
            entry
                .name
                .len()
                .saturating_add(entry.arguments.len())
                .saturating_add(if entry.arguments.is_empty() { 1 } else { 2 })
        })
        .max()
        .unwrap_or(0);

    let window = completion_window(
        matches.len(),
        selected,
        menu_window(matches.len(), COMPLETION_WINDOW, max_rows),
    );
    let mut rows: Vec<String> = Vec::with_capacity(window.len().saturating_add(1));
    for index in window.clone() {
        let Some(entry) = matches.get(index) else {
            continue;
        };
        let left = if entry.arguments.is_empty() {
            format!("/{}", entry.name)
        } else {
            format!("/{} {}", entry.name, entry.arguments)
        };
        let body = format!("{left:<width$}  {}", entry.summary);
        if index == selected {
            rows.push(styled(&accent, &format!("> {body}")));
        } else {
            rows.push(styled(&dim, &format!("  {body}")));
        }
    }

    // How far through the list this window is, so a reader can tell a list that
    // ends here from one that continues. Shown only when there is more to see.
    if matches.len() > window.len() && rows.len() < max_rows {
        let first = window.start.saturating_add(1);
        let last = window.end;
        rows.push(styled(
            &dim,
            &format!("  {first}-{last} of {}", matches.len()),
        ));
    }
    rows
}

/// Returns how many completions the line offers.
///
/// Counted from the table rather than from the rendered rows, because the rows
/// carry a position line that is not a command.
#[must_use]
fn completion_matches(commands: &[CommandCandidate<'_>], line: &str) -> usize {
    matching_commands(commands, line).len()
}

/// Places a custom command's expansion in the draft for review and returns
/// the note saying so. Without a terminal there is no draft, so the note
/// carries the expansion itself.
fn expand_into_draft(
    reader: &mut rune_term::input::KeyReader,
    active: bool,
    name: &str,
    text: &str,
    model: Option<&str>,
) -> String {
    let uses = model
        .map(|model| format!("; the turn uses model {model}"))
        .unwrap_or_default();
    if active {
        reader.replace(text);
        format!("/{name} expanded into the draft{uses}; edit it, then press enter")
    } else {
        format!("/{name} expanded{uses}:\n{text}")
    }
}

/// One value a command's argument menu offers: the row it shows and the text
/// choosing it inserts.
#[derive(Clone, PartialEq, Eq, Debug)]
struct CommandValue {
    /// What the row shows.
    label: String,
    /// What replaces the partial word.
    value: String,
}

impl CommandValue {
    /// A value shown as itself.
    fn plain(value: impl Into<String>) -> Self {
        let value = value.into();
        Self {
            label: value.clone(),
            value,
        }
    }
}

/// The closed set of values a command takes, and the one in force.
type CommandValues = (Vec<CommandValue>, Option<String>);

/// Returns the values `/{name}` takes and the current one, for the commands
/// whose argument is one of a known set.
fn command_values(host: &SessionHost, name: &str) -> Option<CommandValues> {
    match name {
        "model" | "models" => Some((
            lock_value(&host.model_ids)
                .iter()
                .map(CommandValue::plain)
                .collect(),
            Some(host.model_name()),
        )),
        "agent" => {
            let paths = Paths::from_process();
            let workspace = host.context.workspace();
            let found = crate::agent_profiles::discover(&paths, workspace);
            Some((
                found
                    .profiles
                    .iter()
                    .map(|profile| CommandValue {
                        label: format!("{}  {}", profile.name, profile.description),
                        value: profile.name.clone(),
                    })
                    .collect(),
                lock_value(&host.agent)
                    .as_ref()
                    .map(|profile| profile.name.clone()),
            ))
        }
        "effort" => Some((
            accepted_efforts(host)
                .iter()
                .map(|effort| CommandValue::plain(effort.as_str()))
                .collect(),
            Some(host.effective_effort().1.as_str().to_owned()),
        )),
        "permissions" => Some((
            [
                PermissionMode::Ask,
                PermissionMode::Auto,
                PermissionMode::FullAccess,
            ]
            .iter()
            .map(|mode| CommandValue::plain(mode.as_str()))
            .collect(),
            Some(host.mode().as_str().to_owned()),
        )),
        "theme" => Some((
            theme_names(&Paths::from_process())
                .into_iter()
                .map(CommandValue::plain)
                .collect(),
            Some(lock_value(&host.theme_name).clone()),
        )),
        "statusline" => Some((
            rune_core::config::STATUSLINE_FIELDS
                .iter()
                .map(|field| CommandValue::plain(*field))
                .collect(),
            None,
        )),
        "resume" => {
            let workspace = Utf8PathBuf::from(host.workspace.as_str());
            let current = host.session_id_name();
            let mut rows = session_log::list_scoped(&Paths::from_process(), Some(&workspace));
            crate::overview::waiting_first(&mut rows);
            Some((
                rows.iter()
                    .map(|summary| CommandValue {
                        label: crate::resume_picker::value_label(summary),
                        value: summary.id.clone(),
                    })
                    .collect(),
                Some(current),
            ))
        }
        _ => None,
    }
}

/// Splits a line being given a command's argument into the command name, the
/// partial word and the byte where that word starts. A line with a second
/// word is past the point a value menu helps.
fn value_query(line: &str) -> Option<(&str, &str, usize)> {
    let rest = line.strip_prefix('/')?;
    let (name, partial) = rest.split_once(' ')?;
    if name.is_empty() || partial.chars().any(char::is_whitespace) {
        return None;
    }
    Some((name, partial, line.len().saturating_sub(partial.len())))
}

/// The values a command's menu offers for one line, best match first.
fn matching_values<'a>(values: &'a CommandValues, partial: &str) -> Vec<&'a CommandValue> {
    let labels: Vec<&str> = values.0.iter().map(|value| value.label.as_str()).collect();
    rune_term::commands::fuzzy_rank(partial, &labels)
        .into_iter()
        .filter_map(|index| values.0.get(index))
        .collect()
}

/// Draws a command's value menu like the command menu: the selected row in
/// Accent, the rest Dim, the current value marked.
fn value_rows(
    matches: &[&CommandValue],
    current: Option<&str>,
    selected: usize,
    theme: &Theme,
    depth: ColorDepth,
    max_rows: usize,
) -> Vec<String> {
    if max_rows == 0 || matches.is_empty() {
        return Vec::new();
    }
    let accent = theme.sgr(Slot::Accent, depth);
    let dim = theme.sgr(Slot::Dim, depth);
    let window = completion_window(
        matches.len(),
        selected,
        menu_window(matches.len(), COMPLETION_WINDOW, max_rows),
    );
    let mut rows: Vec<String> = Vec::with_capacity(window.len().saturating_add(1));
    for index in window.clone() {
        let Some(entry) = matches.get(index) else {
            continue;
        };
        let mark = if current == Some(entry.value.as_str()) {
            " (current)"
        } else {
            ""
        };
        let body = format!("{}{mark}", transcript::sanitize(&entry.label));
        if index == selected {
            rows.push(styled(&accent, &format!("> {body}")));
        } else {
            rows.push(styled(&dim, &format!("  {body}")));
        }
    }
    if matches.len() > window.len() && rows.len() < max_rows {
        rows.push(styled(
            &dim,
            &format!(
                "  {}-{} of {}",
                window.start.saturating_add(1),
                window.end,
                matches.len()
            ),
        ));
    }
    rows
}

/// Handles a key while a command's value menu is open. Returns true when the
/// key was used: the arrows move, Tab inserts the chosen value, and Enter
/// inserts it unless the word is already a complete value, which runs.
fn value_key(
    key: KeyAction,
    reader: &mut rune_term::input::KeyReader,
    values: &CommandValues,
    selected: &mut usize,
) -> bool {
    let line = reader.line().to_owned();
    let Some((_, partial, start)) = value_query(&line) else {
        return false;
    };
    let matches = matching_values(values, partial);
    if matches.is_empty() {
        return false;
    }
    match key {
        KeyAction::Up => {
            *selected = selected.saturating_sub(1);
            true
        }
        KeyAction::Down => {
            *selected = selected
                .saturating_add(1)
                .min(matches.len().saturating_sub(1));
            true
        }
        KeyAction::Submit if values.0.iter().any(|value| value.value == partial) => false,
        KeyAction::Complete | KeyAction::Submit => {
            if let Some(chosen) = matches.get(*selected) {
                let prefix = line.get(..start).unwrap_or_default();
                reader.replace(&format!("{prefix}{}", chosen.value));
            }
            *selected = 0;
            true
        }
        _ => false,
    }
}

/// Returns the word after a leading slash, when the line is one.
///
/// A line with a space in it is a command already being given its arguments, so
/// there is nothing left to complete.
fn slash_word(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('/')?;
    if rest.chars().any(char::is_whitespace) {
        return None;
    }
    Some(rest)
}

/// Reports a model choice through the renderer.
///
/// The picker runs with the terminal in raw mode, where a line written straight
/// to the stream lands at the caret inside the live region: the next frame
/// paints over it, and the status block it pushed down is left behind as a
/// second copy.
fn report_model_choice(
    host: &SessionHost,
    sink: &mut LockedSink,
    chosen: &str,
    unsaved: Option<&RuneError>,
) -> Result<()> {
    let line = match unsaved {
        None => format!("model set to {chosen}"),
        Some(err) => format!(
            "model set to {chosen} for this session; it could not be saved: {}",
            err.message()
        ),
    };
    flush_lines(host, sink, &[line])
}

/// Returns the prompts recorded for a workspace, oldest first.
///
/// A missing history is not an error: recall is a convenience, and a session
/// without it is still usable.
fn recorded_prompts(
    history: Option<&crate::prompt_history::History>,
    workspace: &Utf8Path,
) -> Vec<String> {
    history
        .map(|history| {
            history
                .for_workspace(workspace)
                .iter()
                .map(|entry| entry.text.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// The recorded prompts the idle prompt recalls and searches, oldest first.
#[derive(Clone, Copy)]
struct RecordedPrompts<'a> {
    /// Prompts recorded in this workspace.
    here: &'a [String],
    /// Prompts recorded in every workspace.
    all: &'a [String],
}

/// Returns every recorded prompt, oldest first.
fn all_prompts(history: Option<&crate::prompt_history::History>) -> Vec<String> {
    history
        .map(|history| {
            history
                .entries()
                .iter()
                .map(|entry| entry.text.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// Renders the session's current state.
///
/// Reads nothing from disk, because the point of the command is to answer
/// questions about the running session rather than about the machine.
#[must_use]
fn render_status(info: &SessionInfo<'_>) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "model          {}", info.model);
    let _ = writeln!(out, "provider       {}", info.provider);
    let _ = writeln!(out, "endpoint       {}", info.endpoint);
    let _ = writeln!(out, "permissions    {}", info.mode.label());
    let _ = writeln!(out, "effort         {}", info.effort);
    let _ = writeln!(out, "session        {}", info.session_id);
    let _ = writeln!(out, "workspace      {}", info.workspace);
    let _ = writeln!(out, "terminal       {}", info.terminal);
    let _ = writeln!(out, "colors         {}", info.depth.name());
    let _ = write!(
        out,
        "context        {}",
        footer::format_tokens(info.context_used)
    );
    if info.context_limit == 0 {
        // A window that is not known is left unnamed rather than shown as a
        // share of a number this program does not have.
        let _ = writeln!(out, " (window unknown)");
    } else {
        let percent = info
            .context_used
            .saturating_mul(100)
            .checked_div(info.context_limit)
            .unwrap_or(0)
            .min(100);
        let _ = writeln!(
            out,
            " of {} ({percent}%)",
            footer::format_tokens(info.context_limit)
        );
    }
    if let Some(source) = info.context_source {
        let _ = writeln!(out, "context source {source} (estimate)");
    } else {
        let _ = writeln!(out, "context source provider-reported");
    }
    out.trim_end().to_owned()
}

/// Renders what this session has spent.
///
/// Counted from saved and live turns rather than read back from the
/// ledger, because the ledger records which model served a request but not
/// which session asked for it, and a command that reported the machine's whole
/// spend would be answering a different question.
///
/// Amounts are estimates from the prices known for each model. A request no
/// price is known for is counted as unknown, never as free.
#[must_use]
fn render_cost(info: &SessionInfo<'_>) -> String {
    let totals = &info.totals;
    if totals.requests == 0 {
        return "no requests have been made in this session yet".to_owned();
    }
    let cost = totals.cost();
    let words = |cost: Cost| cost.words(dollars).unwrap_or_default();
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} this session ({} requests, {} in, {} out)",
        spent_words(cost),
        totals.requests,
        footer::format_tokens(totals.input_tokens),
        footer::format_tokens(totals.output_tokens)
    );
    if cost.unpriced > 0 && cost.known.is_some() {
        let _ = writeln!(
            out,
            "no price is known for {} of these requests",
            cost.unpriced
        );
    }
    let row = |out: &mut String, model: &str, used: &ModelTotals| {
        let percent = (used.cached.saturating_mul(100))
            .checked_div(used.input)
            .unwrap_or(0);
        let _ = writeln!(
            out,
            "  {model}   {} req   in {}  cached {} ({percent}%)  out {}  reasoning {}   {}",
            used.requests,
            footer::format_tokens(used.input),
            footer::format_tokens(used.cached),
            footer::format_tokens(used.output),
            footer::format_tokens(used.reasoning),
            words(used.tally.cost())
        );
    };
    for (model, used) in &totals.by_model {
        row(&mut out, model, used);
    }
    if !totals.helper_models.is_empty() {
        out.push_str("helpers\n");
        for (model, used) in &totals.helper_models {
            row(&mut out, model, used);
        }
    }
    if let Some(limit) = info.spend_limit {
        let cost = info.counted;
        let left = limit.saturating_sub(cost.known.unwrap_or(0));
        let _ = writeln!(
            out,
            "budget {}: {}{} left",
            dollars(limit),
            if cost.unpriced > 0 { "at most " } else { "" },
            dollars(left)
        );
        if cost.covered > 0 {
            out.push_str(BUDGET_AND_PLAN);
        }
    }
    out.trim_end().to_owned()
}

/// Builds the `/context` rows for the request the next turn would send.
fn context_view(host: &SessionHost, history: &History) -> Result<Vec<String>> {
    if history.is_empty() {
        return Ok(vec!["no request has been sent yet".to_owned()]);
    }
    let mut copy = history.clone();
    let plan = turn::request_plan(host, &mut copy);
    let window = host.context_window().unwrap_or(0);
    let breakdown = rune_agent::tokens::context_breakdown(
        host.dialect(),
        &plan,
        Host::instruction_sizes(host),
        history.anchor(),
        rune_agent::tokens::ceiling(window, &host.limits),
    )?;
    Ok(render_context(
        &breakdown,
        host.width(),
        &host.theme(),
        host.depth,
        host.ascii,
    ))
}

/// Letter that marks each context part where colour is not available.
fn context_letter(part: &str) -> char {
    match part {
        "base_prompt" => 'b',
        "tool_schemas" => 's',
        "skill_catalog" => 'k',
        "project_instructions" => 'p',
        "repository_map" => 'm',
        "user_messages" => 'u',
        "assistant_text" => 'a',
        "reasoning" => 'r',
        "tool_results" => 't',
        "checkpoint" => 'c',
        _ => 'o',
    }
}

/// Colour slot of each context part in the bar.
const fn context_slot(letter: char) -> Slot {
    match letter {
        'b' => Slot::Accent,
        's' => Slot::Function,
        'k' => Slot::Keyword,
        'p' => Slot::Heading,
        'm' => Slot::Number,
        'u' => Slot::UserRail,
        'a' => Slot::Fg,
        'r' => Slot::Comment,
        't' => Slot::String,
        'c' => Slot::Warning,
        _ => Slot::Dim,
    }
}

/// Label of a context part in the listing.
fn context_label(part: &str) -> String {
    part.replace('_', " ")
}

/// Splits `cells` bar cells between the parts by their share of `ceiling`.
///
/// A part too small for one cell goes to `other`. The parts' cells and the
/// free cells always add up to `cells`.
fn context_cells(
    parts: &BTreeMap<&'static str, u64>,
    ceiling: u64,
    cells: usize,
) -> (Vec<(char, usize)>, usize) {
    let share = |tokens: u64| -> usize {
        let scaled = u128::from(tokens)
            .saturating_mul(cells as u128)
            .saturating_add(u128::from(ceiling / 2))
            .checked_div(u128::from(ceiling.max(1)))
            .unwrap_or(0);
        usize::try_from(scaled).unwrap_or(usize::MAX)
    };
    let mut other = parts.get("other").copied().unwrap_or(0);
    let mut drawn = Vec::new();
    for (part, tokens) in parts {
        if *part == "other" || *tokens == 0 {
            continue;
        }
        let count = share(*tokens);
        if count == 0 {
            other = other.saturating_add(*tokens);
        } else {
            drawn.push((context_letter(part), count));
        }
    }
    let other_cells = share(other);
    if other_cells > 0 {
        drawn.push(('o', other_cells));
    }
    // Rounding may overshoot a full window: trim the largest parts first.
    let mut used: usize = drawn.iter().map(|(_, count)| *count).sum();
    while used > cells {
        let Some(largest) = drawn.iter_mut().max_by_key(|(_, count)| *count) else {
            break;
        };
        largest.1 = largest.1.saturating_sub(1);
        used = used.saturating_sub(1);
    }
    drawn.retain(|(_, count)| *count > 0);
    (drawn, cells.saturating_sub(used))
}

/// Renders the `/context` view: a bar, the totals, and one row per part.
fn render_context(
    breakdown: &rune_agent::tokens::ContextBreakdown,
    width: u16,
    theme: &Theme,
    depth: ColorDepth,
    ascii: bool,
) -> Vec<String> {
    let reset = rune_term::engine::Style::RESET;
    let letters = depth == ColorDepth::Ansi16 || depth == ColorDepth::None;
    let total = breakdown.total_tokens;
    let estimated = if breakdown.anchored {
        ""
    } else {
        " (estimated)"
    };
    let mut rows = Vec::new();
    match breakdown.ceiling_tokens {
        Some(ceiling) => {
            let cells = usize::from(width.saturating_sub(2)).min(60);
            let (drawn, free) = context_cells(&breakdown.parts, ceiling, cells);
            let mut bar = String::new();
            for (letter, count) in drawn {
                let mark = if letters {
                    letter.to_string()
                } else if ascii {
                    "#".to_owned()
                } else {
                    "\u{2588}".to_owned()
                };
                let _ = write!(
                    bar,
                    "{}{}{reset}",
                    theme.sgr(context_slot(letter), depth),
                    mark.repeat(count)
                );
            }
            let gap = if ascii || letters { "." } else { "\u{2591}" };
            let _ = write!(
                bar,
                "{}{}{reset}",
                theme.sgr(Slot::Dim, depth),
                gap.repeat(free)
            );
            rows.push(bar);
            let percent = total.saturating_mul(100).checked_div(ceiling).unwrap_or(0);
            rows.push(format!(
                "{} of {} tokens ({percent}%){estimated} \u{b7} compaction at {} \u{b7} {} free",
                footer::format_tokens(total),
                footer::format_tokens(ceiling),
                footer::format_tokens(ceiling),
                footer::format_tokens(breakdown.free_tokens.unwrap_or(0))
            ));
        }
        None => rows.push(format!(
            "{} tokens{estimated}, window size unknown",
            footer::format_tokens(total)
        )),
    }
    let mut parts: Vec<(&&str, &u64)> = breakdown
        .parts
        .iter()
        .filter(|(_, tokens)| **tokens > 0)
        .collect();
    parts.sort_by(|left, right| right.1.cmp(left.1).then(left.0.cmp(right.0)));
    let percent_of = |tokens: u64| {
        if total == 0 {
            0.0
        } else {
            #[allow(clippy::cast_precision_loss)]
            let share = tokens as f64 * 100.0 / total as f64;
            share
        }
    };
    for (part, tokens) in parts {
        let letter = context_letter(part);
        let mark = if letters {
            letter.to_string()
        } else if ascii {
            "#".to_owned()
        } else {
            "\u{2588}".to_owned()
        };
        rows.push(format!(
            "{}{mark}{reset} {:<20} {:>8} {:>5.1}%",
            theme.sgr(context_slot(letter), depth),
            context_label(part),
            tokens,
            percent_of(*tokens)
        ));
        if **part == *"tool_results" {
            let mut tools: Vec<(&String, &u64)> = breakdown.tool_results.iter().collect();
            tools.sort_by(|left, right| right.1.cmp(left.1).then(left.0.cmp(right.0)));
            for (tool, tokens) in tools.into_iter().take(5) {
                rows.push(format!(
                    "    {tool:<20} {tokens:>8} {:>5.1}%",
                    percent_of(*tokens)
                ));
            }
        }
    }
    rows
}

/// Lists the status row fields, or turns one on or off for this session.
///
/// A field turned back on returns to its place in the default order.
fn set_statusline(host: &SessionHost, requested: Option<&str>) -> String {
    let mut shown = lock_value(&host.statusline);
    let Some(name) = requested else {
        let fields = StatusField::ALL
            .into_iter()
            .chain(shown.iter().copied())
            .fold(Vec::new(), |mut order: Vec<StatusField>, field| {
                if !order.contains(&field) {
                    order.push(field);
                }
                order
            })
            .into_iter()
            .map(|field| {
                let state = if shown.contains(&field) { "on" } else { "off" };
                format!("{} {state}", field.name())
            })
            .collect::<Vec<_>>();
        // Accessible output is one line per event, so the list is one line.
        return if host.accessible {
            format!("status line: {}", fields.join(", "))
        } else {
            fields.join("\n")
        };
    };
    let Some(field) = StatusField::from_name(name) else {
        let names: Vec<&str> = StatusField::ALL.iter().map(|field| field.name()).collect();
        return format!(
            "unknown status field `{name}`; fields: {}",
            names.join(", ")
        );
    };
    if let Some(at) = shown.iter().position(|&shown| shown == field) {
        shown.remove(at);
        return format!("{} off", field.name());
    }
    let rank = |field: StatusField| StatusField::ALL.iter().position(|&known| known == field);
    let at = shown
        .iter()
        .position(|&other| rank(other) > rank(field))
        .unwrap_or(shown.len());
    shown.insert(at, field);
    format!("{} on", field.name())
}

/// Returns the branch checked out in the repository that holds `workspace`,
/// or the first seven characters of a detached commit.
///
/// Reads `HEAD` directly, a few KiB at most, without starting a process.
fn git_branch(workspace: &Utf8Path) -> Option<String> {
    use std::io::Read as _;
    const LIMIT: u64 = 4096;
    let read = |path: &Utf8Path| -> Option<String> {
        let mut text = String::new();
        std::fs::File::open(path)
            .ok()?
            .take(LIMIT)
            .read_to_string(&mut text)
            .ok()?;
        Some(text)
    };
    let dot_git = workspace
        .ancestors()
        .map(|dir| dir.join(".git"))
        .find(|path| path.exists())?;
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let link = read(&dot_git)?;
        let target = Utf8Path::new(
            link.lines()
                .find_map(|line| line.strip_prefix("gitdir: "))?
                .trim(),
        );
        if target.is_absolute() {
            target.to_path_buf()
        } else {
            dot_git.parent()?.join(target)
        }
    };
    let head = read(&git_dir.join("HEAD"))?;
    let head = head.trim();
    if let Some(name) = head.strip_prefix("ref: refs/heads/") {
        return (!name.is_empty()).then(|| name.to_owned());
    }
    if head.len() >= 7 && head.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return head.get(..7).map(str::to_owned);
    }
    None
}

/// Shows the spend limit, or sets it from an amount in dollars, or turns it off.
/// Shows or sets whether sandboxed shell commands may use the network.
/// Runs `/mcp login <server>` with the terminal handed over the way the
/// external editor gets it, then reconnects the server with its new token.
fn mcp_login(
    host: &SessionHost,
    settings: &Settings,
    paths: &Paths,
    workspace: &Utf8Path,
    name: &str,
) -> String {
    /// Writes straight to the terminal, ending lines for raw mode.
    struct Terminal<'a>(&'a SessionHost);
    impl std::io::Write for Terminal<'_> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let text = String::from_utf8_lossy(bytes).replace('\n', "\r\n");
            self.0.show(text.as_bytes());
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let result = {
        let _screen = {
            let _frame = host
                .screen
                .frame
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            host.screen
                .transcript_open
                .store(true, std::sync::atomic::Ordering::Relaxed);
            let screen = TranscriptScreen(host);
            host.show(b"\x1b[?1049h\x1b[0m\x1b[2J\x1b[H");
            rune_term::modes::mark(|modes| modes.alternate_screen = true);
            screen
        };
        crate::mcp::login_server(
            settings,
            paths,
            workspace,
            name,
            false,
            true,
            &mut Terminal(host),
        )
    };
    match result {
        Ok(config) => {
            let reconnected = lock_value(&host.mcp_panel).logged_in(name, &config, paths);
            match reconnected {
                Ok(message) => format!("logged in to {name}; {message}"),
                Err(error) => format!("logged in to {name}; {}", error.message()),
            }
        }
        Err(error) => error.message().to_owned(),
    }
}

/// Runs `/mcp`: the server list, or one action on a named server.
fn mcp_command(panel: &Mutex<crate::mcp::Panel>, requested: Option<&str>) -> String {
    let mut panel = lock_value(panel);
    let Some(requested) = requested else {
        return panel.render();
    };
    let usage = "usage: /mcp [reconnect|login|disable <server>]".to_owned();
    let mut words = requested.split_whitespace();
    let (Some(action), Some(name), None) = (words.next(), words.next(), words.next()) else {
        return usage;
    };
    let result = match action {
        "reconnect" => panel.reconnect(name),
        "disable" => panel.disable(name),
        _ => return usage,
    };
    result.unwrap_or_else(|error| error.message().to_owned())
}

fn set_network(host: &SessionHost, requested: Option<&str>) -> String {
    use std::sync::atomic::Ordering;
    let state = |on: bool| if on { "on" } else { "off" };
    match requested {
        None => {
            let on = host.network.load(Ordering::Relaxed);
            let hosts = host.permission_settings.network_hosts.as_ref();
            let only = hosts.filter(|_| !on).map_or_else(String::new, |hosts| {
                format!(", except for {}", crate::sandbox::listed_hosts(hosts))
            });
            let offline = if lock_value(&host.endpoint).offline {
                " (offline mode overrides it)"
            } else {
                ""
            };
            format!("shell network: {}{only}{offline}", state(on))
        }
        Some(choice @ ("on" | "off")) => {
            let on = choice == "on";
            if host.network.swap(on, Ordering::Relaxed) != on {
                host.queue_update(
                    if on {
                        "Commands now have network access."
                    } else {
                        "Commands no longer have network access."
                    }
                    .to_owned(),
                );
            }
            format!("shell network: {} for this session", state(on))
        }
        Some(_) => "usage: /network on|off".to_owned(),
    }
}

/// An amount to the millionth of a dollar, with its currency sign.
fn dollars(micro: u64) -> String {
    format!("${}", rune_net::models_dev::dollars(micro))
}

/// Says what a session spent: `spent $0.001234`, or `cost unknown`.
fn spent_words(cost: Cost) -> String {
    match cost.words(dollars) {
        Some(words) if words != rune_net::cost::UNKNOWN && cost.known.is_some() => {
            format!("spent {words}")
        }
        Some(words) => words,
        None => "nothing spent yet".to_owned(),
    }
}

/// What a budget does not hold back.
const BUDGET_AND_PLAN: &str = "the budget does not apply to requests that your ChatGPT plan covers";

fn set_budget(host: &SessionHost, requested: Option<&str>) -> String {
    let mut spent = spent_words(host.counted());
    if rune_net::chatgpt::is_plan(host.provider_name()) {
        spent = format!("{spent}; {BUDGET_AND_PLAN}");
    }
    let Some(requested) = requested else {
        let limit = host.spend_limit.lock().ok().and_then(|limit| *limit);
        return match limit {
            Some(limit) => format!(
                "spend limit ${}; {spent}",
                rune_net::models_dev::dollars(limit)
            ),
            None => format!("no spend limit; {spent}"),
        };
    };
    let limit = if requested == "off" {
        None
    } else {
        let Some(micro) = requested
            .trim_start_matches('$')
            .parse::<f64>()
            .ok()
            .filter(|dollars| dollars.is_finite() && *dollars > 0.0 && *dollars < 1e9)
            .map(|dollars| (dollars * 1_000_000.0).round() as u64)
        else {
            return format!("`{requested}` is not an amount; use /budget 0.50 or /budget off");
        };
        Some(micro)
    };
    if let Ok(mut current) = host.spend_limit.lock() {
        *current = limit;
    }
    match limit {
        Some(limit) => format!(
            "spend limit set to ${}; {spent}",
            rune_net::models_dev::dollars(limit)
        ),
        None => format!("spend limit removed; {spent}"),
    }
}

/// Shows the reasoning effort, or sets it when a level is named.
///
/// Only a level the provider's dialect can express is accepted, so the
/// setting never claims an effort the request cannot carry.
/// Locks the session's rules, which a poisoned lock does not invalidate.
fn lock_rules(rules: &Mutex<RuleSet>) -> std::sync::MutexGuard<'_, RuleSet> {
    rules
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Shows the permission mode, or switches it for the calls that follow.
///
/// The rules are rebuilt from the session's settings for the new mode, so
/// the switch is the same as having started in it. Moving to a mode that
/// allows less also forgets what was approved for the session.
fn set_permissions(host: &SessionHost, requested: Option<&str>) -> String {
    let current = host.mode();
    let Some(requested) = requested else {
        return permissions_panel(host);
    };
    if let Some(number) = requested.strip_prefix("delete") {
        return delete_rule(host, number.trim());
    }
    let Some(mode) = PermissionMode::from_name(requested) else {
        return format!("`{requested}` is not a permission mode; choose ask, auto, or full-access");
    };
    let mut settings = host.rule_settings();
    settings.permission_mode = mode;
    let rules = match crate::permissions::validated(&settings) {
        Ok(rules) => rules,
        Err(err) => return format!("permissions unchanged: {err}"),
    };
    *lock_rules(&host.rules) = rules;
    *host
        .mode
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = mode;
    let name = match mode {
        PermissionMode::Ask => "ask",
        PermissionMode::Auto => "auto",
        PermissionMode::FullAccess => "full-access",
    };
    host.queue_update(format!("Permission mode is now {name}."));
    if mode < current
        && let Ok(mut grants) = host.grants.lock()
    {
        grants.clear();
    }
    format!(
        "permissions set to {} for the calls that follow",
        mode.label()
    )
}

/// A configured rule as `/permissions` lists it: `allow shell "git status *"`.
fn rule_text(rule: &rune_policy::rules::Rule) -> String {
    format!(
        "{} {} {:?}",
        rule.outcome.as_str(),
        rule.tool.escape_debug(),
        rule.pattern
    )
}

/// The mode, the session grants and the configured rules, numbered for
/// `/permissions delete <n>`. Built-in rules are left to `rune permissions`.
fn permissions_panel(host: &SessionHost) -> String {
    use std::fmt::Write as _;

    let mut out = format!(
        "permission mode: {}\nsession grants:\n",
        host.mode().label()
    );
    let grants = lock_value(&host.grants);
    if grants.is_empty() {
        out.push_str("  (none)\n");
    }
    for grant in grants.entries() {
        let _ = writeln!(out, "  {} {}", grant.tool, grant.target.escape_debug());
    }
    drop(grants);
    out.push_str("saved rules:\n");
    let configured = crate::permissions::configured(&host.rule_settings());
    if configured.is_empty() {
        out.push_str("  (none)\n");
    }
    for (index, entry) in configured.iter().enumerate() {
        let source = match &entry.source {
            crate::permissions::RuleSource::UserFile(_) => "user file".to_owned(),
            crate::permissions::RuleSource::SavedFromPrompt(date) => {
                format!("saved {date}, this project")
            }
            crate::permissions::RuleSource::ProjectFile(_) => "project file".to_owned(),
        };
        let _ = writeln!(
            out,
            "  {}. {}  ({source})",
            index.saturating_add(1),
            rule_text(&entry.rule)
        );
    }
    out.trim_end().to_owned()
}

/// Deletes rule `n` of the panel from the user file and from this session.
fn delete_rule(host: &SessionHost, number: &str) -> String {
    let settings = host.rule_settings();
    let configured = crate::permissions::configured(&settings);
    let Some(n) = number
        .parse::<usize>()
        .ok()
        .filter(|n| (1..=configured.len()).contains(n))
    else {
        return format!("`{number}` is not a saved rule number; /permissions lists them");
    };
    let entry = &configured[n.saturating_sub(1)];
    if let crate::permissions::RuleSource::ProjectFile(path) = &entry.source {
        return format!("rule {n} comes from {path} in the repository; edit that file");
    }
    // User rules come first in the panel, in the order the session holds them.
    let Some(rule) = settings
        .user_rules
        .iter()
        .filter(|rule| crate::permissions::applies_here(rule, &settings))
        .nth(n.saturating_sub(1))
        .cloned()
    else {
        return format!("`{number}` is not a saved rule number; /permissions lists them");
    };
    let Some(path) = host.user_config_file() else {
        return "there is no user configuration file".to_owned();
    };
    let result = rune_policy::settings::update(&path, |old| {
        let old = old.unwrap_or_default();
        let missing = || {
            RuneError::new(
                ErrorCode::InvalidConfiguration,
                format!(
                    "rule {n} is not in a [[permission.rules]] block of {path}; remove it by hand"
                ),
            )
        };
        let text = without_rule_block(old, &rule).ok_or_else(missing)?;
        toml::from_str::<rune_core::config::UserConfig>(&text).map_err(|_| missing())?;
        Ok(text)
    });
    if let Err(err) = result {
        return err.message().to_owned();
    }
    {
        let mut user_rules = lock_value(&host.user_rules);
        if let Some(position) = user_rules.iter().position(|kept| *kept == rule) {
            user_rules.remove(position);
        }
    }
    lock_rules(&host.rules).remove(&entry.rule);
    format!("deleted rule {n}: {}", rule_text(&entry.rule))
}

/// Removes the first `[[permission.rules]]` block whose fields equal `rule`.
///
/// A block runs from its header line to the line before the next line that
/// starts with `[`, or to the end of the file. Returns None when no block
/// matches.
fn without_rule_block(text: &str, rule: &rune_core::config::ConfiguredRule) -> Option<String> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let starts = |line: &str| line.trim_start().starts_with('[');
    let mut index = 0;
    while index < lines.len() {
        if lines[index].trim() != "[[permission.rules]]" {
            index = index.saturating_add(1);
            continue;
        }
        let end = lines[index.saturating_add(1)..]
            .iter()
            .position(|line| starts(line))
            .map_or(lines.len(), |offset| {
                index.saturating_add(1).saturating_add(offset)
            });
        let block = lines[index..end].concat();
        let parsed = toml::from_str::<rune_core::config::UserConfig>(&block)
            .ok()
            .and_then(|config| config.permission)
            .map(|table| table.rules);
        if parsed.as_deref() == Some(std::slice::from_ref(rule)) {
            return Some([lines[..index].concat(), lines[end..].concat()].concat());
        }
        index = end;
    }
    None
}

/// Returns the mode Shift+Tab moves to, and whether it plans.
///
/// The cycle is ask, auto, then plan on auto's rules. Full access is never
/// entered this way; leaving it goes to ask.
const fn next_mode(mode: PermissionMode, planning: bool) -> (PermissionMode, bool) {
    match (mode, planning) {
        (_, true) | (PermissionMode::FullAccess, false) => (PermissionMode::Ask, false),
        (PermissionMode::Ask, false) => (PermissionMode::Auto, false),
        (PermissionMode::Auto, false) => (PermissionMode::Auto, true),
    }
}

/// Moves to the next mode of the cycle and returns the line that names it.
fn cycle_mode(host: &SessionHost) -> String {
    let planning = host.planning.load(std::sync::atomic::Ordering::Relaxed);
    let current = host.mode();
    let (mode, plan) = next_mode(current, planning);
    if mode != current {
        let message = set_permissions(host, Some(mode.as_str()));
        if host.mode() != mode {
            return message;
        }
    }
    host.planning
        .store(plan, std::sync::atomic::Ordering::Relaxed);
    if plan && !planning {
        host.queue_update("Plan mode is on: only reads and plan updates run.".to_owned());
    } else if planning && !plan {
        host.queue_update("Plan mode is off; changes and commands may run.".to_owned());
    }
    format!("mode: {}", if plan { "plan" } else { mode.label() })
}

/// Returns the prompt marker, coloured for the mode and naming plan mode in
/// words so colour is not the only signal.
fn prompt_marker(host: &SessionHost) -> String {
    let planning = host.planning.load(std::sync::atomic::Ordering::Relaxed);
    let slot = if planning {
        Slot::Warning
    } else {
        match host.mode() {
            PermissionMode::Ask => Slot::Fg,
            PermissionMode::Auto => Slot::Success,
            PermissionMode::FullAccess => Slot::Error,
        }
    };
    let open = host.theme().sgr(slot, host.depth());
    let marker = rune_term::shell::prompt();
    if planning {
        format!("{} {}", styled(&open, "plan"), styled(&open, marker))
    } else {
        styled(&open, marker)
    }
}

/// Returns the efforts the current model accepts: its own list when the
/// compatibility table names one, else the dialect's.
fn accepted_efforts(host: &SessionHost) -> &'static [Effort] {
    let (_, traits) = host.compat.resolve(&host.model_name());
    if traits.efforts.is_empty() {
        host.dialect.capabilities().efforts
    } else {
        traits.efforts
    }
}

/// Moves the effort to the next level the current model accepts, wrapping
/// after the last, and names the level now in force.
fn cycle_effort(host: &SessionHost) -> String {
    let accepted = accepted_efforts(host);
    let Some(&first) = accepted.first() else {
        return format!("{} takes no effort setting", host.model_name());
    };
    let (_, current) = host.effective_effort();
    let next = accepted
        .iter()
        .position(|effort| *effort == current)
        .and_then(|at| accepted.get(at.saturating_add(1)))
        .copied()
        .unwrap_or(first);
    set_effort(host, Some(next.as_str()));
    format!("effort: {next}")
}

/// The models the model key steps through: the `model_cycle` setting, or the
/// models this session has used, newest first.
fn model_cycle_list(host: &SessionHost) -> Vec<String> {
    let configured = &host.permission_settings.model_cycle;
    if configured.is_empty() {
        lock_value(&host.recent_models).clone()
    } else {
        configured.clone()
    }
}

/// Switches to the model after the current one in the cycle list, wrapping
/// after the last, and names it. With the recent models as the list, the one
/// after the current is the model used before it, so the key toggles between
/// the two newest.
fn cycle_model(host: &SessionHost) -> String {
    let list = model_cycle_list(host);
    let current = host.model_name();
    let next = list
        .iter()
        .position(|model| *model == current)
        .and_then(|at| at.saturating_add(1).checked_rem(list.len()))
        .unwrap_or(0);
    let Some(chosen) = list.get(next).filter(|model| **model != current).cloned() else {
        return NO_MODEL_TO_CYCLE.to_owned();
    };
    let resolved = host
        .usage_paths
        .as_ref()
        .map(|paths| crate::model_limits::resolve(&host.permission_settings, paths, &chosen, None));
    host.set_model(
        &chosen,
        resolved.as_ref().and_then(|limits| limits.context_window),
        resolved.as_ref().and_then(|limits| limits.max_output),
    );
    lock_value(&host.model_vision).take();
    format!("model: {chosen}")
}

/// Shown when the model key has nothing to switch to.
const NO_MODEL_TO_CYCLE: &str =
    "no other model to switch to; pick one with /model, or list some in model_cycle";

/// Lists the agent profiles, or switches the session to one.
///
/// Switching applies the profile's model, effort and permission mode the way
/// `/model`, `/effort` and `/permissions` would, filters the advertised tools
/// to its allow list, and tells the model through an update: the instructions
/// the session opened with stay as they were, so the cached prefix survives.
fn set_agent(
    host: &SessionHost,
    settings: &Settings,
    paths: &Paths,
    requested: Option<&str>,
) -> String {
    use std::fmt::Write as _;

    let workspace = host.context.workspace().to_owned();
    let Some(name) = requested else {
        let found = crate::agent_profiles::discover(paths, &workspace);
        let active = lock_value(&host.agent)
            .as_ref()
            .map(|profile| profile.name.clone());
        let mut out = String::new();
        if found.profiles.is_empty() {
            let _ = write!(
                out,
                "no agent profiles; add {}/<name>.md or {}",
                rune_core::agent_profile::PROJECT_DIR,
                paths
                    .config_root
                    .join(rune_core::agent_profile::USER_DIR)
                    .join("<name>.md")
            );
        } else {
            out.push_str("agent profiles:");
            let width = found
                .profiles
                .iter()
                .map(|profile| profile.name.len())
                .max()
                .unwrap_or(0);
            for profile in &found.profiles {
                let marker = if active.as_deref() == Some(profile.name.as_str()) {
                    "*"
                } else {
                    " "
                };
                let _ = write!(
                    out,
                    "\n {marker} {:width$}  {:7}  {}",
                    profile.name,
                    profile.origin.as_str(),
                    profile.description
                );
            }
            out.push_str("\n/agent <name> switches");
        }
        for line in &found.diagnostics {
            let _ = write!(out, "\nwarning: {line}");
        }
        return out;
    };
    let profile = match crate::agent_profiles::load(paths, &workspace, name) {
        Ok(profile) => profile,
        Err(err) => return format!("agent profile unchanged: {}", error_note(&err)),
    };
    let mut lines = vec![format!("agent profile set to {}", profile.name)];
    if let Some(notice) = profile.unknown_notice() {
        lines.push(format!("warning: {notice}"));
    }
    if let Some(model) = &profile.model {
        let resolved = crate::model_limits::resolve(settings, paths, model, None);
        host.set_model(model, resolved.context_window, resolved.max_output);
        lock_value(&host.model_vision).take();
        lines.push(format!("model set to {}", host.model_name()));
    }
    if let Some(effort) = profile.effort {
        lines.push(set_effort(host, Some(effort.as_str())));
    }
    if let Some(mode) = profile.permission_mode {
        lines.push(set_permissions(host, Some(mode.as_str())));
    }
    if let Some(tools) = &profile.tools {
        lines.push(if tools.is_empty() {
            "tools: none".to_owned()
        } else {
            format!("tools: {}", tools.join(", "))
        });
    }
    host.queue_update(crate::agent_profiles::switch_update(&profile));
    *lock_value(&host.agent) = Some(profile);
    lines.join("\n")
}

fn set_effort(host: &SessionHost, requested: Option<&str>) -> String {
    let model = host.model_name();
    let accepted = accepted_efforts(host);
    let names = accepted
        .iter()
        .map(|effort| effort.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let Some(requested) = requested else {
        let (_, current) = host.effective_effort();
        return format!("effort is {current}; {model} accepts {names}");
    };
    let Some(level) = rune_net::provider::ALL_EFFORTS
        .iter()
        .copied()
        .find(|effort| effort.as_str() == requested)
    else {
        return format!("`{requested}` is not an effort this provider accepts; choose {names}");
    };
    *host
        .effort
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = level;
    host.effort_set
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let effective = rune_net::compat::clamp_effort(level, accepted);
    if effective == level {
        return format!("effort set to {level} for the requests that follow");
    }
    // The answer says it, so the next turn does not say it again.
    host.effort_noticed
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert((model.clone(), level.as_str()));
    format!(
        "effort set to {effective} for the requests that follow ({level} is not accepted by {model})"
    )
}

/// Renders the settings that govern the running session.
#[must_use]
fn render_settings(info: &SessionInfo<'_>) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "model          {}", info.model);
    let _ = writeln!(out, "provider       {}", info.provider);
    let _ = writeln!(out, "permissions    {}", info.mode.label());
    let _ = writeln!(out, "effort         {}", info.effort);
    let _ = write!(
        out,
        "context window {}",
        if info.context_limit == 0 {
            "unknown".to_owned()
        } else {
            footer::format_tokens(info.context_limit)
        }
    );
    let _ = writeln!(out);
    out.trim_end().to_owned()
}

/// Adopts the selected model's real context window.
///
/// The endpoint is asked what it serves and the published catalog fills in the
/// capacity it does not state. A failure is not reported and does not stop the
/// session: the window already in force, from the configuration or the compiled
/// default, is what applies, and reminding a user of a lookup they cannot act
/// on would only be noise at startup.
fn resolve_context_window(host: &SessionHost, settings: &Settings, paths: &Paths) {
    let Ok(catalog) = crate::provider_setup::fetch_catalog(settings, paths, CONTEXT_LOOKUP_TIMEOUT)
    else {
        return;
    };
    crate::connections::remember_models(paths, settings, &catalog.models);
    *lock_value(&host.model_ids) = catalog
        .models
        .iter()
        .map(|model| model.id.clone())
        .collect();
    let current = host.model_name();
    let model = catalog.models.iter().find(|model| model.id == current);
    let resolved = crate::model_limits::resolve(settings, paths, &current, model);
    host.adopt_context_window(
        resolved.context_window,
        stated_before_listing(resolved.context_source),
    );
    host.vision.store(
        model.is_some_and(|model| model.capabilities.vision),
        std::sync::atomic::Ordering::Relaxed,
    );
    *lock_value(&host.model_vision) = known_vision(model);
    if !stated_before_listing(resolved.output_source)
        && let Some(output) = resolved.max_output
    {
        host.output_limit
            .store(output, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Returns whether a limit came from a source the session already applied at
/// startup and a listing must not replace.
const fn stated_before_listing(source: crate::model_limits::LimitSource) -> bool {
    matches!(
        source,
        crate::model_limits::LimitSource::Setting
            | crate::model_limits::LimitSource::ConfiguredModel
    )
}

/// How long the session waits for the endpoint's model list at startup.
///
/// Short, because a user is waiting for a prompt: the figure is an improvement
/// on the compiled default rather than something the session cannot run without.
const CONTEXT_LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Models the session remembers for the model key when no list is configured.
const RECENT_MODELS: usize = 3;

/// How long the model picker waits for a provider's list before it says that
/// the provider did not answer.
///
/// Shorter than the command line's wait, because a user is watching the list.
const MODEL_PICKER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Resolves the theme for a session.
///
/// A terminal that accepts no color gets the colorless theme whatever the
/// configuration names, because the setting expresses a preference and the
/// terminal states a capability.
fn resolve_theme(settings: &Settings, paths: &Paths, light: bool) -> (Theme, Option<String>) {
    resolve_theme_for(
        settings,
        paths,
        std::env::var_os("NO_COLOR").is_some(),
        light,
    )
}

/// Resolves the theme for a stated terminal capability.
///
/// The capability is a parameter because reading it from the environment makes a
/// test that asserts the colorless path pass or fail depending on the shell it
/// happens to run in.
fn resolve_theme_for(
    settings: &Settings,
    paths: &Paths,
    accepts_no_color: bool,
    light: bool,
) -> (Theme, Option<String>) {
    if accepts_no_color {
        return (Theme::no_color(), None);
    }
    let name = settings.theme.as_deref();
    match theme_named(name, light, paths) {
        Ok(theme) => (theme, None),
        Err(err) => {
            let (fallback, polarity) = if light {
                (Theme::light(), "light")
            } else {
                (Theme::dark(), "dark")
            };
            let warning = format!(
                "theme {}: {}; using {polarity}",
                name.unwrap_or_default(),
                err.message()
            );
            (fallback, Some(warning))
        }
    }
}

/// Resolves a theme name against the configuration and data theme folders.
fn theme_named(name: Option<&str>, light: bool, paths: &Paths) -> Result<Theme> {
    Theme::try_resolve(
        name,
        light,
        &paths.config_root.join("themes"),
        &paths.themes_dir(),
    )
}

/// Refuses a `--theme` that names no theme, on a dark terminal or a light one:
/// which of them this is has yet to be asked.
pub fn check_theme(name: &str, paths: &Paths) -> Result<()> {
    let found = theme_named(Some(name), false, paths);
    let found = found.or_else(|err| theme_named(Some(name), true, paths).map_err(|_| err));
    found.map(|_| ()).map_err(|err| {
        RuneError::invalid_field("--theme", format!("theme {name}: {}", err.message()))
            .with_hint(THEME_USAGE.replace("use /theme <name>", "the themes are"))
    })
}

/// What `/theme` says where no picker can be drawn.
const THEME_USAGE: &str = "use /theme <name>: auto, dark, light, high-contrast, colorblind, ansi, ember, fjord, moss, dusk, or a file in the themes folder";

/// Lets the user pick a theme, previewing each highlighted one live.
///
/// Enter keeps and saves the highlighted theme; Esc and Ctrl-C put back the
/// theme in force before the picker. Returns the line to report, if any.
fn choose_theme(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    paths: &Paths,
) -> Result<Option<String>> {
    let before = host.theme();
    let current = lock_value(&host.theme_name).clone();
    let mut picker = rune_term::picker::Picker::new(
        "themes",
        theme_names(paths),
        rune_term::picker::DEFAULT_WINDOW,
    )
    .with_current(Some(current.as_str()))
    .with_fuzzy();
    let marker = rune_term::shell::prompt();
    let draft = reader.line().to_owned();
    reader.clear();
    let light = host.terminal_is_light();
    let preview = |picker: &rune_term::picker::Picker| {
        if before.base() == rune_term::theme::Base::Mono {
            return;
        }
        if let Some(name) = picker.selected()
            && let Ok(theme) = theme_named(Some(name), light, paths)
        {
            host.set_theme(theme);
        }
    };
    let chosen = loop {
        let room = host.menu_room();
        let below = picker_menu(&mut picker, &host.theme(), host.depth, room);
        draw_prompt(reader, host, out, &below, marker, None)?;
        let Some(key) = next_key(reader, host) else {
            continue;
        };
        match key {
            KeyAction::Suspend => suspend_session(host, out)?,
            KeyAction::Submit | KeyAction::Complete => {
                if let Some(choice) = picker.selected().map(str::to_owned) {
                    break Some(choice);
                }
            }
            KeyAction::Interrupt | KeyAction::Cancel | KeyAction::Escape => break None,
            response @ (KeyAction::Up | KeyAction::Down) => {
                if response == KeyAction::Up {
                    picker.up();
                } else {
                    picker.down();
                }
                preview(&picker);
            }
            KeyAction::Transcript => view_transcript(reader, host)?,
            KeyAction::ExternalEditor | KeyAction::HistorySearch => {}
            KeyAction::Ignored
            | KeyAction::CycleReasoning
            | KeyAction::ModeCycle
            | KeyAction::TogglePlan
            | KeyAction::EffortCycle
            | KeyAction::ModelCycle
            | KeyAction::Help
            | KeyAction::PasteImage
            | KeyAction::ExpandChip
            | KeyAction::PullQueued
            | KeyAction::Agents
            | KeyAction::Queue => {
                picker.set_query(reader.line());
                preview(&picker);
            }
        }
    };
    reader.replace(&draft);
    if let Some(name) = chosen {
        return Ok(Some(set_theme_named(host, paths, &name)));
    }
    host.set_theme(before);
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

/// Whether a model takes images, when its catalog entry says: an entry that
/// only names the model leaves every capability at its unknown default.
fn known_vision(model: Option<&rune_net::catalog::ModelMetadata>) -> Option<bool> {
    model
        .map(|model| model.capabilities)
        .filter(|capabilities| *capabilities != rune_net::catalog::Capabilities::unknown())
        .map(|capabilities| capabilities.vision)
}

/// Runs `/image <path>`: puts the file in the draft as an image chip.
fn attach_image_command(
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
    workspace: &Utf8Path,
    path: &str,
) -> String {
    if path.is_empty() {
        return "usage: /image <path>".to_owned();
    }
    if let Some(refusal) = host.image_refusal() {
        return refusal;
    }
    let resolved = if Utf8Path::new(path).is_absolute() {
        Utf8PathBuf::from(path)
    } else {
        workspace.join(path)
    };
    let Ok(meta) = std::fs::metadata(&resolved).map(|meta| (meta.is_file(), meta.len())) else {
        return format!("{path} does not exist");
    };
    let image = resolved.extension().is_some_and(|extension| {
        matches!(
            extension.to_ascii_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "gif" | "webp"
        )
    });
    if !meta.0 || !image {
        return format!("{path} is not a PNG, JPEG, GIF or WebP image");
    }
    reader.attach_image(resolved.into_std_path_buf(), meta.1);
    String::new()
}

/// The prompt `/init` sends, as a normal turn.
const INIT_PROMPT: &str =
    "Write an AGENTS.md file at the repository root for coding agents working here. Find out,
by reading files and running only read-only commands, and include only what you verified:
1. How to build, test, lint and format, as exact commands, and how to run one test.
2. The layout: the main directories and what each holds, in one line each.
3. Conventions the code follows that a newcomer would get wrong (error handling, naming,
   test placement), each with a file that shows it.
Keep it under 60 lines, plain Markdown, no marketing, no guesses. If AGENTS.md exists,
keep what is still true and correct the rest. Create or update it with a file tool.";

/// What `/tasks` says when the shell holds no running command.
const NO_TASKS: &str = "no commands are running";

/// How many output lines `/tasks` shows for one command.
const TASK_TAIL_LINES: usize = 20;

/// Renders how long a command has run, in whole seconds, minutes or hours.
fn task_age(elapsed: std::time::Duration) -> String {
    let secs = elapsed.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs / 60) % 60)
    }
}

/// Returns one row per running command: its id, age, command and last line.
fn task_rows(tasks: &[rune_tools::BackgroundTask], width: usize, ascii: bool) -> Vec<String> {
    const COMMAND: usize = 40;
    tasks
        .iter()
        .map(|task| {
            let flat = |text: &str| -> String {
                transcript::sanitize(text)
                    .chars()
                    .map(|ch| if ch.is_whitespace() { ' ' } else { ch })
                    .collect()
            };
            let head = format!(
                "{}  {}  {}",
                task.id,
                task_age(task.started.elapsed()),
                shorten(&flat(&task.command), COMMAND, ascii)
            );
            let line = flat(task.last_line.trim());
            let room = width
                .saturating_sub(rune_term::width::str_width(&head))
                .saturating_sub(2);
            if line.is_empty() || room == 0 {
                head
            } else {
                format!("{head}  {}", shorten(&line, room, ascii))
            }
        })
        .collect()
}

/// Returns the `/tasks` rows where no picker can run.
fn task_list(host: &SessionHost) -> Vec<String> {
    let tasks = host.background_tasks();
    if tasks.is_empty() {
        return vec![NO_TASKS.to_owned()];
    }
    let mut lines = vec![String::from("running commands")];
    lines.extend(task_rows(&tasks, usize::from(host.width()), host.ascii));
    lines
}

/// Runs a picker over `items` and returns the index of the chosen one.
fn pick_index(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    title: &str,
    items: &[String],
) -> Result<Option<usize>> {
    let mut picker =
        rune_term::picker::Picker::new(title, items.to_vec(), rune_term::picker::DEFAULT_WINDOW);
    let marker = rune_term::shell::prompt();
    loop {
        let room = host.menu_room();
        let below = picker_menu(&mut picker, &host.theme(), host.depth, room);
        draw_prompt(reader, host, out, &below, marker, None)?;
        let Some(key) = next_key(reader, host) else {
            continue;
        };
        match key {
            KeyAction::Suspend => suspend_session(host, out)?,
            KeyAction::Submit | KeyAction::Complete => {
                // By position, so two equal rows stay two choices.
                if picker.selected().is_some() {
                    return Ok(Some(picker.cursor()));
                }
            }
            KeyAction::Interrupt | KeyAction::Cancel | KeyAction::Escape => return Ok(None),
            KeyAction::Up => {
                picker.up();
            }
            KeyAction::Down => {
                picker.down();
            }
            KeyAction::Transcript => view_transcript(reader, host)?,
            KeyAction::ExternalEditor | KeyAction::HistorySearch => {}
            KeyAction::Ignored
            | KeyAction::CycleReasoning
            | KeyAction::ModeCycle
            | KeyAction::TogglePlan
            | KeyAction::EffortCycle
            | KeyAction::ModelCycle
            | KeyAction::Help
            | KeyAction::PasteImage
            | KeyAction::ExpandChip
            | KeyAction::PullQueued
            | KeyAction::Agents
            | KeyAction::Queue => {
                picker.set_query(reader.line());
            }
        }
    }
}

/// What a Windows console without terminal sequences is told at the start.
#[cfg(windows)]
const CONSOLE_WITHOUT_SEQUENCES: &str = "this console does not support terminal sequences; using line mode (Windows Terminal gives the full interface)";

/// What `/rewind` says when the session has no user message yet.
const NOTHING_TO_REWIND: &str = "nothing to rewind yet";

/// The turns after which the double Escape hint is offered.
const REWIND_HINT_TURNS: u64 = 2;

/// The title of the rewind picker.
const REWIND_TITLE: &str = "rewind to before which message?";

/// What to do at the message chosen to rewind to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RewindAction {
    /// Put the message back in the draft.
    Edit,
    /// Leave the draft empty.
    Fork,
}

/// The actions offered when only the conversation can go back.
const REWIND_ACTIONS: [&str; 2] = ["edit and resend", "fork here"];

/// The actions offered when the files can go back too.
const REWIND_FILE_ACTIONS: [&str; 5] = [
    "edit and resend (conversation only)",
    "edit and resend (conversation and files)",
    "fork here (conversation only)",
    "fork here (conversation and files)",
    "restore the files only",
];

/// How `/rewind` is asked with arguments.
const REWIND_USAGE: &str = "usage: /rewind [<n> [conversation|files|both]], where 1 is the newest message; add confirm to restore over files changed outside this session";

/// How the restore of a rewind's files was asked for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RestoreAsked {
    /// From the menu: the changes are shown and agreed to first.
    InMenu,
    /// By name, as `/undo` is, which restores at once.
    Named {
        /// Whether files changed outside the session are replaced as well.
        confirmed: bool,
    },
}

/// What was chosen to rewind to.
struct RewindChoice {
    /// The message's index in log order.
    index: usize,
    /// Its text, as sent.
    text: String,
    /// What to do with the draft, when the conversation goes back.
    conversation: Option<RewindAction>,
    /// The turn to restore the files to before, when they go back.
    files_turn: Option<u64>,
    asked: RestoreAsked,
}

/// What `/rewind` was told to do.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct RewindAsk {
    /// The message, counted back from the newest, which is 1.
    back: usize,
    conversation: bool,
    files: bool,
    confirmed: bool,
}

/// Reads the arguments of `/rewind`; `None` when there are none.
fn parse_rewind(arguments: &str) -> std::result::Result<Option<RewindAsk>, String> {
    let mut words: Vec<&str> = arguments.split_whitespace().collect();
    if words.is_empty() {
        return Ok(None);
    }
    let confirmed = words.last() == Some(&"confirm") && words.pop().is_some();
    let (back, (conversation, files)) = match words.as_slice() {
        [back] | [back, "conversation"] => (back, (true, false)),
        [back, "files"] => (back, (false, true)),
        [back, "both"] => (back, (true, true)),
        _ => return Err(REWIND_USAGE.to_owned()),
    };
    match back.parse::<usize>() {
        Ok(back) if back > 0 => Ok(Some(RewindAsk {
            back,
            conversation,
            files,
            confirmed,
        })),
        _ => Err(REWIND_USAGE.to_owned()),
    }
}

/// The turn whose start the files can go back to with `message`, or why not.
fn rewind_files(
    host: &SessionHost,
    message: &session_log::UserMessage,
) -> std::result::Result<u64, String> {
    let Some(checkpoints) = &host.checkpoints else {
        return Err("this session keeps no checkpoints (they need a git repository)".to_owned());
    };
    let Some(turn) = message.turn else {
        return Err(
            "it was sent while a turn ran, and only the start of a turn is kept".to_owned(),
        );
    };
    // A turn that found the files as the one before left them recorded none.
    match checkpoints.timeline().before_turn(turn) {
        Some(before) if before.complete => Ok(turn),
        Some(_) => Err(crate::checkpoint::incomplete(turn).message().to_owned()),
        None => Err(no_checkpoint(turn).message().to_owned()),
    }
}

/// One row for each message, newest first, saying which changed files.
fn rewind_rows(host: &SessionHost, messages: &[session_log::UserMessage]) -> Vec<String> {
    let timeline = host
        .checkpoints
        .as_ref()
        .map(crate::checkpoint::Checkpoints::timeline)
        .unwrap_or_default();
    messages
        .iter()
        .rev()
        .map(|message| {
            let changed = message
                .turn
                .is_some_and(|turn| timeline.changed_files(turn));
            let mark = if changed { " (changed files)" } else { "" };
            format!("{}{mark}", first_line_cut(&message.text, 60))
        })
        .collect()
}

/// The messages with the numbers `/rewind` takes, for a session without keys.
fn rewind_list(host: &SessionHost, messages: &[session_log::UserMessage]) -> Vec<String> {
    let rows = rewind_rows(host, messages);
    let numbered = rows
        .iter()
        .enumerate()
        .map(|(at, row)| format!("{}. {row}", at.saturating_add(1)));
    numbered.chain([REWIND_USAGE.to_owned()]).collect()
}

/// The rewind asked for by number, or `None` after saying why it cannot be.
fn named_rewind(
    host: &SessionHost,
    messages: &[session_log::UserMessage],
    asked: RewindAsk,
) -> Option<RewindChoice> {
    let Some(message) = messages
        .len()
        .checked_sub(asked.back)
        .and_then(|index| messages.get(index))
    else {
        host.commit_lines(&[format!(
            "there is no message {}: this session has {}",
            asked.back,
            messages.len()
        )]);
        return None;
    };
    let files_turn = match rewind_files(host, message) {
        Ok(turn) => asked.files.then_some(turn),
        Err(_) if !asked.files => None,
        Err(why) => {
            host.commit_lines(&[format!("the files cannot go back to that message: {why}")]);
            return None;
        }
    };
    Some(RewindChoice {
        index: message.index,
        text: message.text.clone(),
        conversation: asked.conversation.then_some(RewindAction::Edit),
        files_turn,
        asked: RestoreAsked::Named {
            confirmed: asked.confirmed,
        },
    })
}

/// What to do with the conversation and whether the files go back, for a row
/// of the actions.
const fn rewind_action(picked: usize) -> (Option<RewindAction>, bool) {
    match picked {
        0 => (Some(RewindAction::Edit), false),
        1 => (Some(RewindAction::Edit), true),
        2 => (Some(RewindAction::Fork), false),
        3 => (Some(RewindAction::Fork), true),
        _ => (None, true),
    }
}

/// Lists the user messages newest first, then what to do at the chosen one.
/// Escape at the actions goes back to the messages; Escape there closes.
fn choose_rewind(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    messages: &[session_log::UserMessage],
) -> Result<Option<RewindChoice>> {
    let rows = rewind_rows(host, messages);
    loop {
        reader.clear();
        let chosen = pick_index(reader, host, out, REWIND_TITLE, &rows)?;
        reader.clear();
        let Some(message) = chosen.and_then(|chosen| messages.iter().rev().nth(chosen)) else {
            return Ok(None);
        };
        let title = first_line_cut(&message.text, 40);
        let files = rewind_files(host, message);
        let picked = match &files {
            Ok(_) => pick_index(
                reader,
                host,
                out,
                &title,
                &REWIND_FILE_ACTIONS.map(str::to_owned),
            )?,
            Err(why) => {
                host.commit_lines(&[format!("the files cannot go back with it: {why}")]);
                // The rows of the conversation alone are every other one.
                pick_index(
                    reader,
                    host,
                    out,
                    &title,
                    &REWIND_ACTIONS.map(str::to_owned),
                )?
                .map(|picked| picked.saturating_mul(2))
            }
        };
        let Some(picked) = picked else {
            continue;
        };
        reader.clear();
        let (conversation, with_files) = rewind_action(picked);
        return Ok(Some(RewindChoice {
            index: message.index,
            text: message.text.clone(),
            conversation,
            files_turn: files.ok().filter(|_| with_files),
            asked: RestoreAsked::InMenu,
        }));
    }
}

/// Restores the files to before `turn`. From the menu it first shows what that
/// would change, files changed outside the session named, and asks. `ready` runs
/// right before a file changes and can still stop it. Returns whether the rewind
/// goes ahead.
fn restore_for_rewind(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    turn: u64,
    asked: RestoreAsked,
    ready: &mut dyn FnMut() -> bool,
) -> Result<bool> {
    use crate::checkpoint::{FileChange, RestoreReport};
    let refused = |lines: &[String]| {
        host.commit_lines(lines);
        Ok(false)
    };
    let mut force = asked == RestoreAsked::Named { confirmed: true };
    let changes = loop {
        match host.restore_before_turn(turn, true, force) {
            Ok(RestoreReport::Done(changes)) => break changes,
            Ok(RestoreReport::OutsideChanges(changes)) => {
                let mut lines = vec![OUTSIDE_CHANGES.to_owned()];
                lines.extend(changes.iter().map(FileChange::line));
                if asked != RestoreAsked::InMenu {
                    lines.push("add confirm to restore anyway; /redo brings them back".to_owned());
                    return refused(&lines);
                }
                host.commit_lines(&lines);
                force = true;
            }
            Err(err) => return refused(&error_lines(&err)),
        }
    };
    if changes.is_empty() {
        host.commit_lines(&["no files changed since that message".to_owned()]);
        return Ok(true);
    }
    if asked == RestoreAsked::InMenu {
        let mut preview = vec![format!("going back to before turn {turn} would")];
        preview.extend(changes.iter().map(|change| change.undo_line(false)));
        host.commit_lines(&preview);
        if !confirm_choice(
            reader,
            host,
            out,
            "restore these files to before that message?",
        )? {
            return Ok(false);
        }
    }
    if !ready() {
        return Ok(false);
    }
    match host.restore_before_turn(turn, false, force) {
        Ok(RestoreReport::Done(changes)) => {
            let mut lines = vec![format!("restored the workspace to before turn {turn}")];
            if asked != RestoreAsked::InMenu {
                lines.extend(changes.iter().map(|change| change.undo_line(true)));
            }
            host.commit_lines(&lines);
            Ok(true)
        }
        Ok(RestoreReport::OutsideChanges(changes)) => {
            refused(&outside_change_lines(&changes, false))
        }
        Err(err) => refused(&error_lines(&err)),
    }
}

/// Lists the running commands in a picker, then shows the chosen one's output
/// or stops it. Returns the lines to commit.
fn choose_task(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
) -> Result<Vec<String>> {
    let tasks = host.background_tasks();
    if tasks.is_empty() {
        return Ok(vec![NO_TASKS.to_owned()]);
    }
    let draft = reader.line().to_owned();
    reader.clear();
    let rows = task_rows(&tasks, usize::from(host.width()), host.ascii);
    let chosen = pick_index(reader, host, out, "running commands", &rows)?;
    let Some(task) = chosen.and_then(|index| tasks.get(index)) else {
        reader.replace(&draft);
        return Ok(Vec::new());
    };
    reader.clear();
    let actions = [String::from("show output"), String::from("stop")];
    let action = pick_index(reader, host, out, &task.id, &actions)?;
    reader.replace(&draft);
    match action {
        Some(0) => {
            let dim = host.theme().sgr(Slot::Dim, host.depth);
            let reset = rune_term::engine::Style::RESET;
            let tail = host
                .registry
                .get("shell")
                .and_then(|tool| tool.background_tail(&task.id, TASK_TAIL_LINES))
                .unwrap_or_default();
            let mut lines = vec![format!("output of {}:", task.id)];
            lines.extend(
                tail.lines()
                    .map(|line| format!("{dim}{}{reset}", transcript::sanitize(line))),
            );
            Ok(lines)
        }
        Some(_) => {
            host.stop_task(&task.id);
            Ok(Vec::new())
        }
        None => Ok(Vec::new()),
    }
}

/// The built-in theme names the picker offers, before the user's own files.
const BUILTIN_THEME_NAMES: [&str; 10] = [
    "auto",
    "dark",
    "light",
    "high-contrast",
    "colorblind",
    "ansi",
    "ember",
    "fjord",
    "moss",
    "dusk",
];

/// Returns the names `/theme` offers: the built-ins, then the stems of the
/// TOML files in the configuration themes folder, sorted.
fn theme_names(paths: &Paths) -> Vec<String> {
    let mut own: Vec<String> = std::fs::read_dir(paths.config_root.join("themes"))
        .into_iter()
        .flatten()
        .filter_map(std::result::Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            name.strip_suffix(".toml").map(str::to_owned)
        })
        .collect();
    own.sort();
    BUILTIN_THEME_NAMES
        .iter()
        .map(|name| (*name).to_owned())
        .chain(own)
        .collect()
}

/// Switches to the named theme and saves it, or reports why it cannot be used
/// and keeps the current one.
fn set_theme_named(host: &SessionHost, paths: &Paths, name: &str) -> String {
    match theme_named(Some(name), host.terminal_is_light(), paths) {
        Ok(theme) => {
            // A terminal without colour stays without it, whatever is chosen.
            if host.theme().base() != rune_term::theme::Base::Mono {
                host.set_theme(theme);
            }
            name.clone_into(&mut lock_value(&host.theme_name));
            match crate::provider_setup::save_key(
                paths,
                "theme",
                Some(toml::Value::String(name.to_owned())),
            ) {
                Ok(()) => format!("theme {name}"),
                Err(err) => format!("theme {name} for this session; it was not saved: {err}"),
            }
        }
        Err(err) => format!("theme {name}: {}", err.message()),
    }
}

/// Adds a finished turn to the usage ledger.
///
/// A ledger write must never end a session, so a failure is reported and the
/// session continues: losing an accounting record is better than losing the
/// conversation, which is already on disk.
/// Longest a changing tool call waits for its turn's start snapshot.
const CHECKPOINT_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Longest a command waits for snapshots before it, when undo has to be able to
/// take it back. After that the user is asked instead.
const HOLD_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Starts the snapshot worker when checkpoints are on and the workspace is a git work tree.
///
/// A store that cannot be opened is reported once and the session runs without it.
fn start_checkpoints(
    paths: &Paths,
    workspace: &Utf8Path,
    enabled: bool,
    session: &str,
    recorder: &Arc<Mutex<Recorder>>,
    notices: &Arc<Mutex<Vec<String>>>,
) -> (Option<crate::checkpoint::Checkpoints>, bool) {
    if !enabled {
        return (None, false);
    }
    let sink = Arc::clone(notices);
    let notify: crate::checkpoint::Notify = Arc::new(move |line| {
        sink.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(line);
    });
    let recorder = Arc::clone(recorder);
    let record: crate::checkpoint::Record = Arc::new(move |event| {
        recorder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .workspace_checkpoint(event)
    });
    crate::checkpoint::open(paths, workspace, session, record, notify)
}

/// The notice a session without a repository shows the first time a command runs.
const NO_REPOSITORY_NOTICE: &str =
    "changes made by commands cannot be undone here (no git repository)";

/// Edit pre-images read back from a session's folder.
#[derive(Debug, Default)]
struct LoadedPreimages {
    /// The original bytes of each file, or `None` for a file that did not exist.
    undo: BTreeMap<Utf8PathBuf, Option<Vec<u8>>>,
    /// Records found, so new ones are numbered after them.
    count: usize,
    /// One line for each record whose bytes are missing.
    notices: Vec<String>,
}

/// One line of `preimages/index.jsonl`.
#[derive(serde::Serialize, serde::Deserialize)]
struct PreimageRecord {
    path: Utf8PathBuf,
    file: Option<String>,
}

/// Saves the pre-image of `path` as record `number` in `dir`.
fn persist_preimage(
    dir: &Utf8Path,
    number: usize,
    path: &Utf8Path,
    bytes: Option<&[u8]>,
) -> Result<()> {
    let mut file = None;
    if let Some(bytes) = bytes {
        let name = format!("{number}.bin");
        rune_core::paths::write_private_bytes(&dir.join(&name), bytes)?;
        file = Some(name);
    }
    let line = serde_json::to_string(&PreimageRecord {
        path: path.to_owned(),
        file,
    })
    .map_err(|err| RuneError::new(ErrorCode::Internal, err.to_string()))?;
    let index = dir.join("index.jsonl");
    let mut text = std::fs::read_to_string(&index).unwrap_or_default();
    text.push_str(&line);
    text.push('\n');
    rune_core::paths::write_private(&index, &text)
}

/// Reads the pre-images a session saved; the first record per path wins.
fn load_preimages(dir: &Utf8Path) -> LoadedPreimages {
    let mut loaded = LoadedPreimages::default();
    let Ok(text) = std::fs::read_to_string(dir.join("index.jsonl")) else {
        return loaded;
    };
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let Ok(record) = serde_json::from_str::<PreimageRecord>(line) else {
            continue;
        };
        loaded.count = loaded.count.saturating_add(1);
        if loaded.undo.contains_key(&record.path) {
            continue;
        }
        let mut bytes = None;
        if let Some(name) = &record.file {
            let Ok(read) = std::fs::read(dir.join(name)) else {
                loaded
                    .notices
                    .push(format!("undo record for {} is missing", record.path));
                continue;
            };
            bytes = Some(read);
        }
        loaded.undo.insert(record.path, bytes);
    }
    loaded
}

/// The objective the instructions carry, read once per prefix.
#[derive(Clone, PartialEq, Eq, Debug)]
enum FrozenObjective {
    /// Not read since the prefix was last rebuilt.
    Unread,
    /// Read, and fixed until the next rebuild.
    Fixed(Option<String>),
}

/// What a session's requests open with, saved or newly built.
struct Opening {
    instructions: String,
    stable_len: usize,
    tools: Vec<ToolSpec>,
    mapped: prompt::MappedInstructions,
    watched: context_watch::Watched,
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
struct PendingUpdate {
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

    fn files(line: String) -> Self {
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
fn queue(pending: &Mutex<Vec<PendingUpdate>>, update: PendingUpdate) {
    let mut pending = lock_value(pending);
    if update.path.is_some() {
        pending.retain(|queued| queued.path != update.path);
    }
    pending.push(update);
}

/// Locks a mutex, recovering the value when a holder panicked.
fn lock_value<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What handling a slash command decided.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Handled {
    /// Carry on with the session.
    Continue,
    /// List the commands still running.
    Tasks,
    /// End the session.
    Exit,
    /// Place this text in the composer for review, with the model the next
    /// turn runs on when the command names one.
    Expand { text: String, model: Option<String> },
    /// Answer this question from the conversation without adding to it.
    Aside(Option<String>),
    /// Forget every recorded prompt.
    ClearHistory,
    /// Send later turns to this model.
    SetModel(String),
    /// Show the reasoning effort, or set it for the requests that follow.
    Effort(Option<String>),
    /// List the agent profiles, or switch the session to one.
    Agent(Option<String>),
    /// Show the mode and saved rules, switch the mode for the calls that
    /// follow, or delete a saved rule.
    Permissions(Option<String>),
    /// Copy this conversation into a new session and continue in the copy.
    Fork,
    /// Fork to before an earlier user message, chosen in a picker.
    Rewind(String),
    /// Enter plan mode, optionally with a task for the composer, or leave it.
    Plan(Option<String>),
    /// Show the spend limit, or set it in dollars, or turn it off.
    Budget(Option<String>),
    /// Show whether shell commands may use the network, or switch it.
    Network(Option<String>),
    /// List the MCP servers, or reconnect, log in to or disable one.
    Mcp(Option<String>),
    /// List the status row fields, or turn one on or off.
    StatusLine(Option<String>),
    /// Ask the user to choose a model from a list.
    PickModel,
    /// Put back the files the session changed.
    Undo,
    /// Undo even when files changed outside the session since its last checkpoint.
    UndoConfirm,
    /// Show what an undo would change without changing anything.
    UndoPreview,
    /// Put back what the last undo restored.
    Redo,
    /// Redo although files changed outside the session.
    RedoConfirm,
    /// Summarize older turns to free the context window.
    Compact,
    /// Show exact summarized and retained record counts without compacting.
    CompactPreview,
    /// Pin an explicit user constraint, or list current pins.
    Pin(Option<String>),
    /// Rebuild the instructions, skills and repository map now.
    Reload,
    /// Switch to the named theme, or choose one.
    Theme(Option<String>),
    /// Show what fills the context window.
    Context,
    /// Put the last reply, a code block of it or the conversation on the
    /// clipboard.
    Copy(String),
    /// Show the changes this session made, under a path when one is given.
    Diff(Option<String>),
    /// Write the conversation to a file, as Markdown, the event log, or HTML.
    Export(String),
    /// Start a fresh conversation in this terminal.
    NewSession,
    /// Give the session a new title.
    Rename(String),
    /// Switch to a saved session, chosen in a picker when no id is given.
    Resume(Option<String>),
    /// Set an explicit objective, or inspect the current one without changes.
    Goal(Option<GoalRequest>),
    /// Configure this terminal so Shift-Enter inserts a newline.
    TerminalSetup,
    /// Send the last failed or interrupted message again.
    Retry,
    /// Ask the model to write `AGENTS.md`.
    Init,
    /// Attach an image file to the next message.
    Image(String),
    /// Connect a provider or replace its key, inside the session.
    Connect(Option<String>),
}

/// What a `/goal` command with arguments asks for.
#[derive(Clone, PartialEq, Eq, Debug)]
struct GoalRequest {
    /// The new objective; absent when the judge is turned on for the active one.
    objective: Option<String>,
    /// The objective's token budget.
    budget: Option<u64>,
    /// Whether the objective is checked before a turn finishes.
    judge: bool,
}

/// Printed for a `/goal --judge` that names no usable objective.
const GOAL_JUDGE_USAGE: &str = "usage: /goal --judge [--budget <positive tokens>] <objective>";

/// Token and request totals for one session.
///
/// Summed here rather than read back from the ledger, which does not record
/// which session a request belonged to.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
struct Totals {
    /// Requests the session has made.
    requests: u64,
    /// Input tokens reported across those requests.
    input_tokens: u64,
    /// Output tokens reported across those requests.
    output_tokens: u64,
    /// Prompt-cache reads reported across those requests.
    cache_read_tokens: u64,
    /// Prompt-cache writes reported across those requests.
    cache_write_tokens: u64,
    /// Reasoning tokens reported across those requests.
    reasoning_tokens: u64,
    /// The main requests of this session, by the model that served them.
    by_model: BTreeMap<String, ModelTotals>,
    /// The helper requests of this session, by model and helper label.
    helper_models: BTreeMap<String, ModelTotals>,
    /// Requests made before the session was resumed. The log keeps their tokens
    /// but not their model, so they can never be priced.
    earlier: u64,
}

/// What one model has used in a session.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
struct ModelTotals {
    /// Requests made.
    requests: u64,
    /// Input tokens reported.
    input: u64,
    /// Input tokens read from the prompt cache.
    cached: u64,
    /// Output tokens reported.
    output: u64,
    /// Reasoning tokens reported.
    reasoning: u64,
    /// What those requests cost.
    tally: Tally,
}

impl ModelTotals {
    /// Adds one request.
    fn add(
        &mut self,
        provider: &str,
        model: &str,
        usage: &rune_net::stream::Usage,
        cost: Option<u64>,
    ) {
        self.requests = self.requests.saturating_add(1);
        self.input = self.input.saturating_add(usage.input_tokens.unwrap_or(0));
        self.cached = self
            .cached
            .saturating_add(usage.cache_read_tokens.unwrap_or(0));
        self.output = self.output.saturating_add(usage.output_tokens.unwrap_or(0));
        self.reasoning = self
            .reasoning
            .saturating_add(usage.reasoning_tokens.unwrap_or(0));
        self.tally.add(provider, model, usage, cost);
    }
}

impl Totals {
    /// Restores persisted counts without dropping usage covered by compaction.
    fn from_saved(state: &rune_session::store::SessionState) -> Self {
        use std::collections::BTreeSet;

        use rune_session::event::SessionEvent;

        // A legacy final message has no finish marker. Explicit boundaries
        // and streaming journals prevent partial answers from counting as one.
        let journalled: BTreeSet<_> = state
            .events
            .iter()
            .filter_map(|frame| match frame.event {
                SessionEvent::AssistantDelta { turn, .. }
                | SessionEvent::AssistantReset { turn }
                | SessionEvent::TurnFinished { turn }
                | SessionEvent::TurnCancelled { turn }
                | SessionEvent::TurnFailed { turn, .. }
                | SessionEvent::TurnInterrupted { turn } => Some(turn),
                _ => None,
            })
            .collect();
        let mut requests = BTreeSet::new();
        let mut current_turn = None;
        for frame in &state.events {
            match frame.event {
                SessionEvent::TurnStarted { turn } => current_turn = Some(turn),
                SessionEvent::TurnFinished { turn } => {
                    requests.insert(turn);
                }
                SessionEvent::AssistantMessage { turn, .. } if !journalled.contains(&turn) => {
                    requests.insert(turn);
                }
                SessionEvent::UsageRecorded { .. } => {
                    if let Some(turn) = current_turn {
                        requests.insert(turn);
                    }
                }
                _ => {}
            }
        }
        let requests = u64::try_from(requests.len()).unwrap_or(u64::MAX);
        Self {
            requests,
            earlier: requests,
            input_tokens: state.usage.input_tokens,
            output_tokens: state.usage.output_tokens,
            ..Self::default()
        }
    }

    /// Returns what the session has cost, as far as it is known.
    fn cost(&self) -> Cost {
        let earlier = Cost {
            known: None,
            unpriced: self.earlier,
            covered: 0,
        };
        self.by_model
            .values()
            .chain(self.helper_models.values())
            .fold(earlier, |cost, row| cost.plus(row.tally.cost()))
    }

    /// Prices the requests that were made before their price was known.
    fn settle(&mut self, prices: &crate::spend::PriceBook) {
        for row in self
            .by_model
            .values_mut()
            .chain(self.helper_models.values_mut())
        {
            row.tally
                .settle(|provider, model, usage, at| prices.cost(provider, model, usage, at));
        }
    }

    /// Adds one turn's usage, or one helper's under its label, to the totals and
    /// to the row of the model that served it.
    ///
    /// A provider that reports no count leaves that field as it was rather than
    /// adding zero, so an absent figure does not look like a measured zero.
    fn record(
        &mut self,
        label: Option<&'static str>,
        provider: &str,
        model: &str,
        usage: &rune_net::stream::Usage,
        cost: Option<u64>,
    ) {
        match label {
            Some(label) => self.helper_models.entry(format!("{model} ({label})")),
            None => self.by_model.entry(model.to_owned()),
        }
        .or_default()
        .add(provider, model, usage, cost);
        self.requests = self.requests.saturating_add(1);
        if let Some(value) = usage.input_tokens {
            self.input_tokens = self.input_tokens.saturating_add(value);
        }
        if let Some(value) = usage.output_tokens {
            self.output_tokens = self.output_tokens.saturating_add(value);
        }
        if let Some(value) = usage.cache_read_tokens {
            self.cache_read_tokens = self.cache_read_tokens.saturating_add(value);
        }
        if let Some(value) = usage.cache_write_tokens {
            self.cache_write_tokens = self.cache_write_tokens.saturating_add(value);
        }
        if let Some(value) = usage.reasoning_tokens {
            self.reasoning_tokens = self.reasoning_tokens.saturating_add(value);
        }
    }
}

/// Returns the single file a content-rewriting tool call will change.
///
/// Renames are captured separately because they affect two paths. A tool that
/// changes something else, such as the shell, is not tracked: what
/// a shell command changed is not knowable from its arguments, and pretending
/// otherwise would offer an undo that does not undo.
fn mutating_path<'a>(name: &str, arguments: &'a serde_json::Value) -> Option<&'a Utf8Path> {
    if name != "write_file" && name != "edit_file" {
        return None;
    }
    arguments
        .get("path")
        .and_then(serde_json::Value::as_str)
        .map(Utf8Path::new)
}

fn preview_snapshot(path: &Utf8Path) -> Result<Option<Vec<u8>>> {
    use std::io::Read as _;
    let cap = rune_tools::mutation::MAX_WRITE_BYTES;
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_file() {
        return Err(RuneError::new(
            ErrorCode::UnsafePath,
            "undo preview requires a regular file",
        ));
    }
    let file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(RuneError::new(
            ErrorCode::UnsafePath,
            "undo preview requires a regular file",
        ));
    }
    if metadata.len() > cap as u64 {
        return Err(RuneError::too_large(
            "undo preview",
            cap.saturating_add(1),
            cap,
        ));
    }
    let mut bytes = Vec::new();
    file.take((cap as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > cap {
        return Err(RuneError::too_large("undo preview", bytes.len(), cap));
    }
    Ok(Some(bytes))
}

/// Refuse a rename before mutation if its undo preimage cannot be captured.
fn rename_snapshot(path: &Utf8Path) -> Result<Vec<u8>> {
    use std::io::Read as _;
    let cap = rune_tools::mutation::MAX_WRITE_BYTES;
    if !std::fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(RuneError::new(
            ErrorCode::UnsafePath,
            "rename source must be a regular file",
        ));
    }
    let file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(RuneError::new(
            ErrorCode::UnsafePath,
            "rename source must be a regular file",
        ));
    }
    if metadata.len() > cap as u64 {
        return Err(RuneError::too_large(
            "rename snapshot",
            metadata.len() as usize,
            cap,
        ));
    }
    let mut bytes = Vec::new();
    file.take((cap as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > cap {
        return Err(RuneError::too_large("rename snapshot", bytes.len(), cap));
    }
    Ok(bytes)
}

/// What the read-only commands report about the running session.
///
/// A struct rather than a list of arguments so adding a field does not change
/// every call site, and so a test can build one without a session.
struct SessionInfo<'a> {
    /// Model the session is sending to.
    ///
    /// Owned because it lives behind a lock that can change while the session
    /// runs, so it cannot be handed out as a reference.
    model: String,
    /// Provider name as written in configuration.
    provider: &'a str,
    /// Endpoint requests are sent to.
    endpoint: &'a str,
    /// Permission mode in force.
    mode: PermissionMode,
    /// Reasoning effort in force.
    effort: Effort,
    /// Session identifier.
    ///
    /// Owned because `/new` replaces it while the session runs, so it cannot be
    /// handed out as a reference.
    session_id: String,
    /// Workspace the session runs in.
    workspace: &'a str,
    /// What the terminal reported at startup, as one line.
    terminal: String,
    /// Color depth the session draws with.
    depth: ColorDepth,
    /// Tokens spent from the context window.
    context_used: u64,
    /// Source of an estimate, absent for live provider-reported readings.
    context_source: Option<&'static str>,
    /// Size of the context window, zero when none is known.
    context_limit: u64,
    /// What this session has spent so far.
    totals: Totals,
    /// The spend at which requests stop, in millionths of a dollar, when set.
    spend_limit: Option<u64>,
    /// What counts against that limit.
    counted: Cost,
}

/// Shown when `/resume` has no terminal to draw a picker on.
const RESUME_USAGE: &str =
    "use /resume <id> to open one; `rune sessions --all` lists those of every folder";

/// Reads a saved session for `/resume`, naming an unknown id plainly.
fn open_saved(
    paths: &Paths,
    raw: &str,
) -> std::result::Result<
    (
        SessionId,
        Recorder,
        History,
        rune_session::store::SessionState,
    ),
    String,
> {
    let unknown = || format!("no session `{raw}`");
    let id: SessionId = raw.parse().map_err(|_| unknown())?;
    if !paths.session_dir(&id).exists() {
        return Err(unknown());
    }
    let (recorder, history) = session_log::load(paths, &id)
        .map_err(|err| format!("could not resume: {}", error_note(&err)))?;
    let state = session_log::inspect(paths, &id)
        .map_err(|err| format!("could not resume: {}", error_note(&err)))?;
    Ok((id, recorder, history, state))
}

/// Makes a saved session the live one: the recorder, history, transcript,
/// totals, id and context reading all come from it, and approvals given for
/// the conversation left behind are dropped. `same_files` says that it goes on
/// from the files as they are. Returns its transcript entries
/// and the notice about stored results that could not be attached.
#[allow(clippy::too_many_arguments)]
fn adopt_session(
    host: &SessionHost,
    recorder: &Mutex<Recorder>,
    history: &mut History,
    paths: &Paths,
    key: &SessionId,
    loaded: Recorder,
    mut resumed: History,
    state: &rune_session::store::SessionState,
    same_files: bool,
) -> Result<(Vec<Entry>, Option<String>)> {
    host.settle_checkpoints();
    host.absorb_helper_usage();
    let next = (key.as_str(), loaded.turn_number());
    let left = std::mem::replace(&mut *lock_value(recorder), loaded).turn_number();
    let known = lock_value(&host.spending).open(
        (&host.session_id_name(), left),
        &lock_value(&host.totals),
        next,
        same_files,
    );
    resumed.freeze_pins();
    let results = attach_results(&mut resumed, paths, key);
    *history = resumed;
    let entries = resumed_entries(history, state);
    *lock_value(&host.last_failed) = interrupted_prompt(state).map(|text| (text, Recovery::None));
    *lock_value(&host.continue_offer) = unfinished_stop(state, history);
    *lock_value(&host.results) = Some(history.result_store().clone());
    host.transcript_history_len
        .store(history.len(), std::sync::atomic::Ordering::Relaxed);
    lock_value(&host.transcript).clone_from(&entries);
    *lock_value(&host.totals) = known.unwrap_or_else(|| Totals::from_saved(state));
    host.follow_session(paths, key, same_files);
    host.leave_conversation(same_files);
    host.reopen_prefix(paths, key);
    if let Ok(mut grants) = host.grants.lock() {
        grants.clear();
    }
    let (used, source) = lock_value(recorder).resumed_context();
    host.forget_context();
    if source.is_some() {
        host.context_used
            .store(used, std::sync::atomic::Ordering::Relaxed);
        *lock_value(&host.context_source) = source;
    } else {
        host.estimate_context(history)?;
    }
    Ok((entries, results))
}

/// What the input loop does after handling one line.
enum Step {
    /// Carry on reading input.
    Continue,
    /// Leave the session.
    Exit,
    /// Ask the user to choose a model before continuing.
    PickModel,
    /// Ask the user to choose a theme.
    PickTheme,
    /// List the commands still running, with a picker where there are keys.
    Tasks,
    /// Send this message again as a new turn.
    Retry(String),
    /// The provider refused: offer to send the same request to another model,
    /// one of another provider first when `elsewhere`.
    AnotherModel { elsewhere: bool },
    /// Connect a provider, then maybe send the failed message again.
    Connect(Option<String>),
    /// Go on with this model, named without the list.
    UseModel(String),
    /// Put back files: undo, undo despite outside changes, or redo.
    Restore(RestoreAsk),
}

/// Handles a slash command.
///
/// An unknown command is reported and the loop continues, because a typo should
/// not end a session.
fn handle_command<W: std::io::Write>(
    name: &str,
    arguments: &str,
    commands: &rune_context::commands::Discovery,
    history: Option<&crate::prompt_history::History>,
    self_workspace: &Utf8Path,
    info: &SessionInfo<'_>,
    output: &mut W,
) -> Result<Handled> {
    match name {
        "quit" | "exit" => Ok(Handled::Exit),
        // A model named inline is taken as given rather than checked against a
        // catalog, because an endpoint may serve a model it does not advertise
        // and a typo is visible in the status line right after.
        // `/models` is accepted as a spelling of `/model`, because reaching for
        // the plural is what most people do first and refusing it teaches
        // nothing.
        "model" | "models" => {
            let requested = arguments.trim();
            if requested.is_empty() {
                return Ok(Handled::PickModel);
            }
            Ok(Handled::SetModel(requested.to_owned()))
        }
        "budget" => Ok(Handled::Budget(
            (!arguments.trim().is_empty()).then(|| arguments.trim().to_owned()),
        )),
        "network" => Ok(Handled::Network(
            (!arguments.trim().is_empty()).then(|| arguments.trim().to_owned()),
        )),
        "mcp" => Ok(Handled::Mcp(
            (!arguments.trim().is_empty()).then(|| arguments.trim().to_owned()),
        )),
        "statusline" => Ok(Handled::StatusLine(
            (!arguments.trim().is_empty()).then(|| arguments.trim().to_owned()),
        )),
        "plan" => Ok(Handled::Plan(
            (!arguments.trim().is_empty()).then(|| arguments.trim().to_owned()),
        )),
        "fork" => Ok(Handled::Fork),
        "rewind" => Ok(Handled::Rewind(arguments.trim().to_owned())),
        "permissions" => Ok(Handled::Permissions(
            (!arguments.trim().is_empty()).then(|| arguments.trim().to_owned()),
        )),
        "effort" => Ok(Handled::Effort(
            (!arguments.trim().is_empty()).then(|| arguments.trim().to_ascii_lowercase()),
        )),
        "agent" => Ok(Handled::Agent(
            (!arguments.trim().is_empty()).then(|| arguments.trim().to_owned()),
        )),
        "compact" if arguments.trim() == "preview" => Ok(Handled::CompactPreview),
        "compact" => Ok(Handled::Compact),
        "btw" => Ok(Handled::Aside(
            (!arguments.trim().is_empty()).then(|| arguments.trim().to_owned()),
        )),
        "reload" => Ok(Handled::Reload),
        "context" => Ok(Handled::Context),
        "theme" => Ok(Handled::Theme(
            (!arguments.trim().is_empty()).then(|| arguments.trim().to_owned()),
        )),
        "pin" => Ok(Handled::Pin(
            (!arguments.trim().is_empty()).then(|| arguments.to_owned()),
        )),
        // Read-only view of this saved branch. CLI forks create independent
        // sessions that can be selected with resume.
        "tree" => {
            let state = session_log::inspect(&Paths::from_process(), &info.session_id.parse()?)?;
            let tree = session_log::tree_of(&state);
            let _ = writeln!(output, "{}", session_log::render_tree(&tree, &state));
            Ok(Handled::Continue)
        }
        "copy" => Ok(Handled::Copy(arguments.trim().to_owned())),
        "diff" => Ok(Handled::Diff(
            (!arguments.trim().is_empty()).then(|| arguments.trim().to_owned()),
        )),
        "export" => Ok(Handled::Export(arguments.trim().to_owned())),
        "tasks" => Ok(Handled::Tasks),
        "terminal-setup" => Ok(Handled::TerminalSetup),
        "retry" => Ok(Handled::Retry),
        "init" => Ok(Handled::Init),
        "image" => Ok(Handled::Image(arguments.trim().to_owned())),
        "connect" | "login" => Ok(Handled::Connect(
            (!arguments.trim().is_empty()).then(|| arguments.trim().to_owned()),
        )),
        "new" => Ok(Handled::NewSession),
        "undo" if arguments.trim() == "preview" => Ok(Handled::UndoPreview),
        "undo" if arguments.trim() == "confirm" => Ok(Handled::UndoConfirm),
        "undo" => Ok(Handled::Undo),
        "redo" if arguments.trim() == "confirm" => Ok(Handled::RedoConfirm),
        "redo" => Ok(Handled::Redo),
        "resume" => {
            let id = arguments.trim();
            Ok(Handled::Resume((!id.is_empty()).then(|| id.to_owned())))
        }
        "rename" => {
            let title = arguments.trim();
            if title.is_empty() {
                let _ = writeln!(output, "usage: /rename <title>");
                return Ok(Handled::Continue);
            }
            Ok(Handled::Rename(title.to_owned()))
        }
        "goal" => {
            let arguments = arguments.trim();
            if arguments.is_empty() {
                return Ok(Handled::Goal(None));
            }
            let (first, remainder) = arguments
                .split_once(char::is_whitespace)
                .unwrap_or((arguments, ""));
            let judge = first == "--judge";
            let arguments = if judge { remainder.trim() } else { arguments };
            if judge && arguments.is_empty() {
                return Ok(Handled::Goal(Some(GoalRequest {
                    objective: None,
                    budget: None,
                    judge,
                })));
            }
            let mut words = arguments.splitn(2, char::is_whitespace);
            if words.next() == Some("--budget") {
                let rest = words.next().unwrap_or_default().trim();
                let mut words = rest.splitn(2, char::is_whitespace);
                let budget = words
                    .next()
                    .unwrap_or_default()
                    .parse::<u64>()
                    .ok()
                    .filter(|value| *value > 0);
                let objective = words.next().unwrap_or_default().trim();
                if let Some(budget) = budget.filter(|_| !objective.is_empty()) {
                    return Ok(Handled::Goal(Some(GoalRequest {
                        objective: Some(objective.to_owned()),
                        budget: Some(budget),
                        judge,
                    })));
                }
                let usage = if judge {
                    GOAL_JUDGE_USAGE
                } else {
                    "usage: /goal --budget <positive tokens> <objective>"
                };
                let _ = writeln!(output, "{usage}");
                return Ok(Handled::Continue);
            }
            Ok(Handled::Goal(Some(GoalRequest {
                objective: Some(arguments.to_owned()),
                budget: None,
                judge,
            })))
        }
        "status" => {
            let _ = writeln!(output, "{}", render_status(info));
            Ok(Handled::Continue)
        }
        "cost" => {
            let _ = writeln!(output, "{}", render_cost(info));
            Ok(Handled::Continue)
        }
        "settings" => {
            let _ = writeln!(output, "{}", render_settings(info));
            Ok(Handled::Continue)
        }
        "history" => {
            let Some(history) = history else {
                let _ = writeln!(output, "no prompt history is available");
                return Ok(Handled::Continue);
            };
            // `here` scopes recall to the workspace the session is running in,
            // which is what a composer offers; anything else is read as a
            // session identifier.
            let entries = match arguments.trim() {
                "" => history.entries(),
                "here" => history.for_workspace(self_workspace),
                "clear" => {
                    // Clearing needs the mutable handle, so it is handled by the
                    // caller, which owns it.
                    return Ok(Handled::ClearHistory);
                }
                session => history.for_session(session),
            };
            if entries.is_empty() {
                // The path is named so a user can find or remove the file, and
                // so an empty result is distinguishable from a missing file.
                let _ = writeln!(output, "no prompts recorded in {}", history.path());
            }
            for (index, entry) in entries.iter().enumerate() {
                let _ = writeln!(output, "{:>4}  {}", index.saturating_add(1), entry.text);
            }
            if !entries.is_empty() {
                let _ = writeln!(
                    output,
                    "\n{} prompt(s) recorded in {}",
                    history.len(),
                    history.path()
                );
            }
            Ok(Handled::Continue)
        }
        "help" => {
            // Read from the same table the dropdown offers, so a command that is
            // listed is one that works and the two cannot drift apart. The table
            // is longer than the summary the dropdown shows, so it is printed as
            // a whole rather than as one line.
            let _ = writeln!(output, "{}", rune_term::commands::render_help());
            // `clear` and the session argument are forms of `/history`, which
            // the table lists once; they are named here so they are findable.
            let _ = writeln!(output, "/history clear  forget every recorded prompt");
            let listing = rune_context::commands::render_listing(&commands.commands);
            let _ = writeln!(output, "{listing}");
            for line in commands
                .commands
                .iter()
                .filter_map(rune_context::commands::Command::ignored_notice)
            {
                let _ = writeln!(output, "{line}");
            }
            // A command file that was refused is invisible otherwise, and a
            // silent skip looks like a file that was never read.
            for warning in &commands.warnings {
                let _ = writeln!(output, "skipped {}: {}", warning.path, warning.reason);
            }
            Ok(Handled::Continue)
        }
        other => {
            let Some(command) = commands.commands.iter().find(|c| c.name == other) else {
                let _ = writeln!(output, "unknown command `/{other}`; try /help");
                return Ok(Handled::Continue);
            };
            let expanded = rune_context::commands::split_arguments(arguments)
                .and_then(|parts| command.expand(&parts));
            match expanded {
                Ok(text) => Ok(Handled::Expand {
                    text,
                    model: command.model.clone(),
                }),
                Err(err) => {
                    let _ = writeln!(output, "{err}");
                    if let Some(hint) = err.hint() {
                        let _ = writeln!(output, "hint: {hint}");
                    }
                    Ok(Handled::Continue)
                }
            }
        }
    }
}

/// The whole plan as one line for accessible mode: progress, then every
/// step with its state.
fn accessible_plan(update: &rune_tools::PlanUpdate) -> String {
    use rune_tools::update_plan::Status;
    let completed = update
        .plan
        .iter()
        .filter(|step| step.status == Status::Completed)
        .count();
    let steps = update
        .plan
        .iter()
        .map(|step| {
            let mark = match step.status {
                Status::Completed => "[x]",
                Status::InProgress => "[~]",
                Status::Pending => "[ ]",
            };
            // A step written over several lines still reads as one.
            let words: Vec<&str> = step.step.split_whitespace().collect();
            format!("{mark} {}", transcript::sanitize(&words.join(" ")))
        })
        .collect::<Vec<_>>()
        .join("; ");
    format!("plan {completed}/{}: {steps}", update.plan.len())
}

/// Output bytes of a command the user ran that the next prompt carries.
const USER_SHELL_TAIL_BYTES: usize = 4_096;

/// Describes a command the user ran for the model: the command, the end of
/// what it printed, and how it exited.
fn user_shell_block(command: &str, output: &ToolOutput) -> String {
    let mut lines: Vec<&str> = output.text.lines().collect();
    if lines
        .first()
        .is_some_and(|line| line.strip_prefix("$ ") == Some(command))
    {
        lines.remove(0);
    }
    let state = lines
        .last()
        .filter(|line| line.starts_with('[') && line.ends_with(']'))
        .map(|line| (*line).to_owned());
    if state.is_some() {
        lines.pop();
    }
    let status = match output.check.as_ref().and_then(|check| check.exit_code) {
        Some(code) => format!("[exit {code}]"),
        None => state.unwrap_or_else(|| String::from("[no exit status]")),
    };
    let body = lines.join("\n");
    let mut block = format!("The user ran a command in the workspace:\n$ {command}\n");
    if body.len() > USER_SHELL_TAIL_BYTES {
        let mut start = body.len().saturating_sub(USER_SHELL_TAIL_BYTES);
        while !body.is_char_boundary(start) {
            start = start.saturating_add(1);
        }
        let _ = writeln!(block, "[... {start} bytes left out]");
        block.push_str(&body[start..]);
        block.push('\n');
    } else if !body.is_empty() {
        block.push_str(&body);
        block.push('\n');
    }
    block.push_str(&status);
    block
}

/// Appends `- {note}` to the workspace `AGENTS.md`, creating it with a heading
/// when missing, and returns the file written.
///
/// The path is resolved inside the workspace alone, so a link that leads out
/// of it is refused rather than followed.
fn append_memory_note(workspace: &Utf8Path, note: &str) -> Result<Utf8PathBuf> {
    let context = ExecutionContext::new(workspace.to_owned());
    let path = rune_tools::resolve(&context, "AGENTS.md")?.path;
    let mut text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::from("# Notes\n\n"),
        Err(err) => {
            return Err(RuneError::new(
                ErrorCode::IoFailure,
                format!("could not read {path}: {err}"),
            ));
        }
    };
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    let _ = writeln!(text, "- {note}");
    std::fs::write(&path, text).map_err(|err| {
        RuneError::new(
            ErrorCode::IoFailure,
            format!("could not write {path}: {err}"),
        )
    })?;
    Ok(path)
}

/// Plan steps drawn in full; a longer plan shows a window of four.
const PLAN_ROWS: usize = 5;

/// Returns the rows that show a plan: every step when there are five or
/// fewer, otherwise four starting one before the step in progress (or at the
/// first pending step) and a row counting the rest.
fn plan_rows(
    update: &rune_tools::PlanUpdate,
    width: usize,
    dim: &str,
    accent: &str,
    ascii: bool,
) -> Vec<String> {
    use rune_tools::update_plan::Status;
    let reset = rune_term::engine::Style::RESET;
    let steps = &update.plan;
    let (start, shown) = if steps.len() <= PLAN_ROWS {
        (0, steps.len())
    } else {
        let window = PLAN_ROWS.saturating_sub(1);
        let anchor = steps
            .iter()
            .position(|step| step.status == Status::InProgress)
            .map(|at| at.saturating_sub(1))
            .or_else(|| steps.iter().position(|step| step.status == Status::Pending))
            .unwrap_or(0);
        (anchor.min(steps.len().saturating_sub(window)), window)
    };
    let room = width.saturating_sub(6);
    let mut rows: Vec<String> = steps
        .iter()
        .skip(start)
        .take(shown)
        .map(|step| {
            let text = shorten(&transcript::sanitize(&step.step), room, ascii);
            match step.status {
                Status::Completed => format!("{dim}  [x] {text}{reset}"),
                Status::InProgress => format!("{accent}  [~] {text}{reset}"),
                Status::Pending => format!("  [ ] {text}"),
            }
        })
        .collect();
    let rest = steps.len().saturating_sub(shown);
    if rest > 0 {
        let ellipsis = if ascii { "..." } else { "\u{2026}" };
        rows.push(format!("{dim}  {ellipsis} {rest} more steps{reset}"));
    }
    rows
}

/// Terminals shorter than this start with the pinned plan hidden.
const PLAN_PIN_MIN_HEIGHT: u16 = 20;

/// Returns the rows of a plan pinned above the prompt: none once every step is
/// completed, one per step up to five, otherwise four steps from the one
/// before the first unfinished step and a count of the rest.
fn pinned_plan_rows(
    plan: &rune_tools::PlanUpdate,
    width: usize,
    dim: &str,
    accent: &str,
    ascii: bool,
) -> Vec<String> {
    use rune_tools::update_plan::Status;
    const SHOWN: usize = 4;
    let reset = rune_term::engine::Style::RESET;
    let steps = &plan.plan;
    let Some(first_open) = steps
        .iter()
        .position(|step| step.status != Status::Completed)
    else {
        return Vec::new();
    };
    let (start, shown) = if steps.len() <= PLAN_ROWS {
        (0, steps.len())
    } else {
        (
            first_open
                .saturating_sub(1)
                .min(steps.len().saturating_sub(SHOWN)),
            SHOWN,
        )
    };
    let room = width.saturating_sub(4);
    let mut rows: Vec<String> = steps
        .iter()
        .skip(start)
        .take(shown)
        .map(|step| {
            let text = shorten(&transcript::sanitize(&step.step), room, ascii);
            match step.status {
                Status::Completed => format!("{dim}[x] {text}{reset}"),
                Status::InProgress => format!("{accent}[~]{reset} {text}"),
                Status::Pending => format!("[ ] {text}"),
            }
        })
        .collect();
    if shown < steps.len() {
        let done = steps
            .iter()
            .filter(|step| step.status == Status::Completed)
            .count();
        let more = steps.len().saturating_sub(shown);
        rows.push(format!(
            "{dim}{done}/{} done, {more} more{reset}",
            steps.len()
        ));
    }
    rows
}

/// How long a turn runs before an unknown focus counts as looking away.
const NOTIFY_AFTER: std::time::Duration = std::time::Duration::from_secs(20);

/// Returns whether a notification is sent, given the terminal's focus and how
/// long the turn has run. Without focus reports only a long turn notifies.
fn should_notify(focus: Tri, ran: std::time::Duration) -> bool {
    match focus {
        Tri::No => true,
        Tri::Unknown => ran > NOTIFY_AFTER,
        Tri::Yes => false,
    }
}

/// Rows an approval prompt shows for a change.
const APPROVAL_PREVIEW_LINES: usize = 20;

/// The largest file an approval diffs against what a write would leave.
const APPROVAL_PREVIEW_BYTES: usize = 256 * 1024;

/// What an approval shows a call would change, in plain text: the diff of an
/// edit, a patch or a write over an existing file, or the head of a new
/// file. A command shows nothing here, since its layout already has it all.
fn approval_preview(
    name: &str,
    arguments: &serde_json::Value,
    workspace: &Utf8Path,
    width: usize,
    ascii: bool,
) -> Vec<String> {
    let render = |hunks: &[rune_term::diff::Hunk<'_>]| {
        rune_term::diff::render(
            hunks,
            &rune_term::diff::DiffStyle::plain(),
            Some(APPROVAL_PREVIEW_LINES),
            width,
            ascii,
        )
    };
    match name {
        "edit_file" => render(&edit_hunks(
            &rune_tools::preview::edit_pairs(arguments),
            None,
        )),
        "apply_patch" => {
            let input = arguments
                .get("input")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let Ok(patch) = rune_tools::apply_patch::parse(input) else {
                return Vec::new();
            };
            let pairs = rune_tools::preview::patch_pairs(&patch);
            render(&edit_hunks(&pairs, None))
        }
        "write_file" => write_preview(arguments, workspace, width, ascii),
        _ => Vec::new(),
    }
}

/// A `write_file` preview: the diff against the file it replaces, or the head
/// of a new one.
fn write_preview(
    arguments: &serde_json::Value,
    workspace: &Utf8Path,
    width: usize,
    ascii: bool,
) -> Vec<String> {
    let Some(path) = arguments.get("path").and_then(serde_json::Value::as_str) else {
        return Vec::new();
    };
    let content = arguments
        .get("content")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let count = content.lines().count();
    let not_shown = || vec![format!("new content is {count} lines; diff not shown")];
    if content.len() > APPROVAL_PREVIEW_BYTES {
        return not_shown();
    }
    let target = workspace.join(path);
    // Only files in the workspace are read for a preview, so a write aimed
    // elsewhere never puts that file's lines on screen.
    let inside = target.starts_with(workspace)
        && !Utf8Path::new(path)
            .components()
            .any(|part| part == camino::Utf8Component::ParentDir);
    match std::fs::metadata(&target) {
        Ok(meta)
            if !inside
                || meta.len() > u64::try_from(APPROVAL_PREVIEW_BYTES).unwrap_or(u64::MAX) =>
        {
            not_shown()
        }
        Ok(_) => match std::fs::read_to_string(&target) {
            Ok(current) => rune_term::diff::render(
                &rune_term::diff::hunks(&current, content, 1),
                &rune_term::diff::DiffStyle::plain(),
                Some(APPROVAL_PREVIEW_LINES),
                width,
                ascii,
            ),
            Err(_) => not_shown(),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let noun = if count == 1 { "line" } else { "lines" };
            std::iter::once(format!("new file, {count} {noun}"))
                .chain(
                    content
                        .lines()
                        .take(APPROVAL_PREVIEW_LINES)
                        .map(|line| format!("+ {}", transcript::sanitize(line))),
                )
                .collect()
        }
        Err(_) => not_shown(),
    }
}

/// Completed and total steps of the conversation's plan, when it has one.
fn plan_progress(history: &History) -> Option<(usize, usize)> {
    let plan = history.plan();
    let done = plan
        .plan
        .iter()
        .filter(|step| step.status == rune_tools::update_plan::Status::Completed)
        .count();
    (!plan.plan.is_empty()).then_some((done, plan.plan.len()))
}

/// One part of the turn summary row.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SummarySegment {
    /// Dropped first when the row is too wide: the highest number goes first.
    priority: u8,
    text: String,
    /// A colour of its own inside the dim row.
    slot: Option<Slot>,
}

/// Bytes the model is taken to read as one token.
const BYTES_PER_TOKEN: usize = 4;

/// Saved tokens below this are not worth a segment.
const SAVED_SHOWN_FROM: usize = 5_000;

/// Summarizes a finished turn in one line: what changed, whether it was
/// tested and verified, what it cost and how long it took.
///
/// Omitted for a turn that used no tool and reported no usage, where the
/// answer is the whole story. The session paints `summary_segments` itself;
/// this is the same row without colour.
#[cfg(test)]
fn turn_summary(
    outcome: &turn::TurnOutcome,
    elapsed: Option<std::time::Duration>,
    cost: Option<u64>,
    plan: Option<(usize, usize)>,
    width: usize,
    ascii: bool,
) -> Option<String> {
    let segments = summary_segments(outcome, elapsed, cost, plan, width, ascii)?;
    Some(
        segments
            .into_iter()
            .map(|segment| segment.text)
            .collect::<Vec<_>>()
            .join(summary_separator(ascii)),
    )
}

fn summary_separator(ascii: bool) -> &'static str {
    if ascii { ", " } else { " \u{b7} " }
}

/// Builds the summary's segments in display order, dropping the least
/// important ones until the row fits in `width` less its indent.
fn summary_segments(
    outcome: &turn::TurnOutcome,
    elapsed: Option<std::time::Duration>,
    cost: Option<u64>,
    plan: Option<(usize, usize)>,
    width: usize,
    ascii: bool,
) -> Option<Vec<SummarySegment>> {
    let executed: Vec<&turn::CallResult> =
        outcome.calls.iter().filter(|call| call.executed).collect();
    let mut segments = Vec::new();
    macro_rules! push {
        ($priority:expr, $text:expr, $slot:expr $(,)?) => {
            segments.push(SummarySegment {
                priority: $priority,
                text: $text,
                slot: $slot,
            })
        };
    }
    let mut changed: Vec<String> = Vec::new();
    let (mut added, mut removed) = (0usize, 0usize);
    // A command that was stopped may have changed files before it was.
    for call in &outcome.calls {
        let paths = rune_agent::verify::changed_paths(call);
        if paths.is_empty() {
            continue;
        }
        for path in paths {
            if !changed.contains(&path) {
                changed.push(path);
            }
        }
        // What a command prints says nothing about the lines it changed.
        if call.output.changes.is_some() {
            continue;
        }
        let (plus, minus) = changed_line_counts(&call.output.text);
        added = added.saturating_add(plus);
        removed = removed.saturating_add(minus);
    }
    if !changed.is_empty() {
        let counts = if added == 0 && removed == 0 {
            String::new()
        } else {
            format!(" +{added} -{removed}")
        };
        push!(
            1,
            format!("{}{counts}", plural(changed.len(), "file")),
            None
        );
    }
    let runs: Vec<(usize, usize)> = executed
        .iter()
        .filter(|call| call.call.name == "shell")
        .filter_map(|call| test_counts(&call.output.text))
        .collect();
    if let Some((passed, failed)) = runs.last() {
        let more = if runs.len() > 1 {
            format!(" ({} runs)", runs.len())
        } else {
            String::new()
        };
        push!(
            2,
            format!(
                "tests {passed}/{} passed{more}",
                passed.saturating_add(*failed)
            ),
            None,
        );
    }
    if let Some(judge) = &outcome.judge {
        push!(4, format!("judge {}", judge.rounds), None);
    }
    if let Some(input) = outcome.usage.input_tokens {
        let cached = outcome
            .usage
            .cache_read_tokens
            .filter(|cached| *cached > 0 && input > 0)
            .map(|cached| {
                format!(
                    " ({}% cached)",
                    cached
                        .saturating_mul(100)
                        .checked_div(input)
                        .unwrap_or_default()
                )
            })
            .unwrap_or_default();
        push!(
            7,
            format!("{} in{cached}", footer::format_tokens(input)),
            None,
        );
    }
    if let Some(output) = outcome.usage.output_tokens {
        push!(8, format!("{} out", footer::format_tokens(output)), None);
    }
    let saved = outcome
        .calls
        .iter()
        .filter_map(|call| {
            let full = call.output.full_text.as_ref()?;
            Some(full.len().saturating_sub(call.output.text.len()))
        })
        .fold(0usize, usize::saturating_add)
        / BYTES_PER_TOKEN;
    if saved >= SAVED_SHOWN_FROM {
        push!(
            9,
            format!(
                "saved {}",
                footer::format_tokens(u64::try_from(saved).unwrap_or(u64::MAX))
            ),
            None,
        );
    }
    if executed.is_empty() && segments.is_empty() && plan.is_none() {
        return None;
    }
    if let Some(cost) = cost {
        push!(6, format!("${}", rune_net::models_dev::dollars(cost)), None);
    }
    if let Some(elapsed) = elapsed {
        push!(5, format_elapsed(elapsed), None);
    }
    if let Some((done, total)) = plan {
        push!(10, format!("plan {done}/{total}"), None);
    }
    // Display order differs from priority: cost, time and plan close the row.
    let rank = |priority: u8| match priority {
        5 => 11,
        6 => 10,
        10 => 12,
        other => other,
    };
    segments.sort_by_key(|segment| rank(segment.priority));
    let room = width.saturating_sub(2);
    let separator = rune_term::width::str_width(summary_separator(ascii));
    let fits = |segments: &[SummarySegment]| {
        let text: usize = segments
            .iter()
            .map(|segment| rune_term::width::str_width(&segment.text))
            .fold(0, usize::saturating_add);
        text.saturating_add(separator.saturating_mul(segments.len().saturating_sub(1))) <= room
    };
    while !fits(&segments) {
        let Some(at) = segments
            .iter()
            .enumerate()
            .max_by_key(|(_, segment)| segment.priority)
            .map(|(at, _)| at)
        else {
            break;
        };
        segments.remove(at);
    }
    (!segments.is_empty()).then_some(segments)
}

/// Lines added and removed by one change, read from the `(+A -R, ...)` or
/// `(new file, N lines, ...)` detail at the end of each result line.
fn changed_line_counts(text: &str) -> (usize, usize) {
    let (mut added, mut removed) = (0usize, 0usize);
    for line in text.lines() {
        let Some(detail) = line
            .trim_end()
            .strip_suffix(')')
            .and_then(|line| line.rsplit_once('('))
            .map(|(_, detail)| detail)
        else {
            continue;
        };
        let mut parts = detail.split(", ").peekable();
        while let Some(part) = parts.next() {
            if part == "new file" {
                let count = parts
                    .peek()
                    .and_then(|next| next.split_whitespace().next())
                    .and_then(|count| count.parse::<usize>().ok());
                added = added.saturating_add(count.unwrap_or_default());
                continue;
            }
            let Some(rest) = part.strip_prefix('+') else {
                continue;
            };
            let mut numbers = rest.split_whitespace();
            let plus = numbers.next().and_then(|count| count.parse::<usize>().ok());
            let minus = numbers
                .next()
                .and_then(|count| count.strip_prefix('-'))
                .and_then(|count| count.parse::<usize>().ok());
            if let Some(plus) = plus {
                added = added.saturating_add(plus);
                removed = removed.saturating_add(minus.unwrap_or_default());
            }
        }
    }
    (added, removed)
}

/// Passed and failed counts from a shell result's `[tests: ...]` header.
fn test_counts(text: &str) -> Option<(usize, usize)> {
    let counts = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("[tests: ")?.strip_suffix(']'))?;
    let (mut passed, mut failed) = (0usize, 0usize);
    for part in counts.split(", ") {
        let mut words = part.split_whitespace();
        let count = words.next().and_then(|count| count.parse::<usize>().ok());
        match (count, words.next()) {
            (Some(count), Some("passed")) => passed = passed.saturating_add(count),
            (Some(count), Some("failed")) => failed = failed.saturating_add(count),
            _ => {}
        }
    }
    Some((passed, failed))
}

/// Renders what a turn produced, as the lines to print.
///
/// Returns the lines rather than writing them, because the renderer is the only
/// component that writes to the terminal. A line printed beside it would move
/// the rows the live region is drawn at, and in raw mode a bare newline moves
/// down without returning to the first column.
fn report_turn(
    outcome: &turn::TurnOutcome,
    host: &SessionHost,
    reasoning: &str,
) -> Result<Vec<String>> {
    // Earlier steps and their calls were written to scrollback as they
    // finished, so what remains is the last step: its reasoning, shown in its
    // own lane above the answer, and the answer itself.
    host.flush_held();
    // An answer that began to reach scrollback while it streamed ends with
    // only the rows not printed yet.
    let answer = host.take_answer_rows();
    let mut entries = event_entries(host);
    if !reasoning.trim().is_empty() {
        entries.push(Entry::reasoning(reasoning.to_owned()));
    }

    if answer.is_none() && !outcome.text.is_empty() {
        entries.push(Entry::assistant(outcome.text.clone()));
    }

    let mut notices = Vec::new();
    match outcome.stop_reason {
        StopReason::ObjectiveBudget => {
            notices.push(Entry::notice("exhausted the objective token budget"));
        }
        StopReason::StepLimit => notices.push(Entry::notice("reached the model step limit")),
        StopReason::Cancelled => notices.push(Entry::notice("interrupted")),
        _ => {}
    }

    let mut rows = host.entry_rows(&entries);
    if let Some(answer) = answer {
        rows.extend(host.spaced(RowKind::Assistant, &answer));
    }
    rows.extend(host.entry_rows(&notices));
    Ok(rows)
}

/// Renders a turn that ended in an error rather than an outcome.
///
/// What streamed before the failure is kept, because the reader watched it
/// arrive and a transcript that dropped it would disagree with the screen.
/// Interrupted answers are also saved and retained in the conversation.
fn report_failed_turn(
    err: &RuneError,
    host: &SessionHost,
    diagnostic: Option<&str>,
    provider: &str,
) -> Vec<String> {
    host.flush_held();
    let answer = host.take_answer_rows();
    let entries = event_entries(host);
    let mut after = Vec::new();
    let partial = host.partial_answer();
    if answer.is_none() && !partial.trim().is_empty() {
        after.push(Entry::assistant(partial));
    }
    if let Some(diagnostic) = diagnostic {
        after.push(Entry::notice(diagnostic));
    }
    let recovery_text = if err.code() == ErrorCode::Cancelled {
        after.push(Entry::notice("interrupted"));
        None
    } else {
        after.push(Entry::error(
            err.message().to_owned(),
            err.hint().map(str::to_owned),
        ));
        let recovery = go_on::recovery_here(host, err, provider);
        // A line-mode session has no empty prompt for Enter to retry from.
        if host.accessible && recovery == Recovery::Retry {
            Some("/retry sends the message again".to_owned())
        } else {
            recovery_row(&recovery, &host.model_name())
        }
    };
    if host.accessible
        && let Some(text) = &recovery_text
    {
        after.push(Entry::notice(text.clone()));
    }
    let mut rows = host.entry_rows(&entries);
    if let Some(answer) = answer {
        rows.extend(host.spaced(RowKind::Assistant, &answer));
    }
    rows.extend(host.entry_rows(&after));
    if !host.accessible
        && let Some(text) = recovery_text
    {
        rows.push(styled(&host.theme().sgr(Slot::Dim, host.depth), &text));
    }
    rows
}

/// The message Enter on `draft` sends again: only an empty draft, and only
/// after a failure that retrying may fix.
fn retry_on_enter(draft: &str, last: Option<&(String, Recovery)>) -> Option<String> {
    match last {
        Some((text, Recovery::Retry)) if draft.trim().is_empty() => Some(text.clone()),
        _ => None,
    }
}

/// What helps after a failed turn.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Recovery {
    /// Sending the message again may work.
    Retry,
    /// The credential was refused; `/connect` replaces it.
    Connect(String),
    /// The credential was accepted and what it asked for was not allowed.
    Account(String),
    /// The endpoint does not serve the model.
    Model,
    /// The conversation is too long for the model.
    Compact,
    /// The provider declined; another model may not.
    Refused,
    /// A limit of the account is reached; another provider may go on.
    Limit {
        provider: String,
        others: Vec<String>,
    },
    /// Nothing in particular.
    None,
}

/// Chooses the recovery a failure offers from its error code.
fn recovery(err: &RuneError, provider: &str) -> Recovery {
    if rune_net::error::is_refusal(err) {
        return Recovery::Refused;
    }
    match err.code() {
        ErrorCode::AuthenticationRequired
            if err.detail().observed.as_deref() == Some("http 403") =>
        {
            Recovery::Account(provider.to_owned())
        }
        ErrorCode::AuthenticationRequired => Recovery::Connect(provider.to_owned()),
        ErrorCode::NotFound if err.message().starts_with("the endpoint returned HTTP ") => {
            Recovery::Model
        }
        ErrorCode::TooLarge => Recovery::Compact,
        ErrorCode::RateLimited
        | ErrorCode::LimitExceeded
        | ErrorCode::TransportFailure
        | ErrorCode::Timeout
        | ErrorCode::IncompleteStream
        | ErrorCode::RequestRejected => Recovery::Retry,
        _ => Recovery::None,
    }
}

/// The row under a failure that names its recovery.
fn recovery_row(recovery: &Recovery, model: &str) -> Option<String> {
    match recovery {
        Recovery::Retry => Some("enter retries   esc dismisses".to_owned()),
        Recovery::Connect(provider) if crate::chatgpt::signs_in(provider) => {
            Some("/connect chatgpt signs in again; enter sends the message again".to_owned())
        }
        Recovery::Account(provider) if crate::chatgpt::signs_in(provider) => {
            Some("/model picks a model of another provider; /connect adds one".to_owned())
        }
        Recovery::Connect(provider) => Some(format!(
            "{provider} refused the credential; /connect stores a new key"
        )),
        Recovery::Account(provider) => Some(format!(
            "{provider} did not allow this; /connect uses another key"
        )),
        Recovery::Model => Some(format!(
            "the endpoint does not serve {model}; /model picks another"
        )),
        Recovery::Compact => Some(
            "the conversation is too long for this model; /compact summarises it, /new starts fresh"
                .to_owned(),
        ),
        Recovery::Refused => {
            Some("/model picks another model; enter sends it the same message".to_owned())
        }
        Recovery::Limit { provider, others } => Some(go_on::limit_row(provider, others)),
        Recovery::None => None,
    }
}

/// The activity row while a provider retry waits: a countdown in whole
/// seconds, or how long the endpoint has been unreachable.
fn retry_row(retry: &ProviderRetry, now: std::time::SystemTime) -> String {
    let seconds = retry
        .retry_at
        .and_then(|at| at.duration_since(now).ok())
        .map_or(0, |left| left.as_millis().div_ceil(1000));
    let (attempt, max) = (retry.attempt, retry.max_attempts);
    match retry.kind {
        "rate_limited" | "quota_exceeded" => {
            format!("rate limited, retrying in {seconds}s (attempt {attempt} of {max})")
        }
        "unreachable" => format!(
            "offline, retrying ({})",
            format_elapsed(
                retry
                    .unreachable_since
                    .map_or_else(Default::default, |since| since.elapsed())
            )
        ),
        _ => format!("provider error, retrying in {seconds}s (attempt {attempt} of {max})"),
    }
}

/// Keeps only the answer bytes the turn has not already added to history.
///
/// An interruption can follow completed model steps or a tool call, whose
/// assistant text is already in history. The live answer may include that
/// prefix, so appending it all would repeat those steps on the next request.
fn retain_partial_answer(history: &mut History, start: usize, partial: &str) {
    let recorded: String = history.turns()[start..]
        .iter()
        .filter(|turn| turn.role == rune_net::message::Role::Assistant)
        .map(|turn| transcript::sanitize(&turn.text()))
        .collect();
    let unrecorded = partial.strip_prefix(&recorded).unwrap_or(partial);
    if !unrecorded.trim().is_empty() {
        history.push_assistant(vec![rune_net::message::ContentPart::Text {
            text: unrecorded.to_owned(),
        }]);
    }
}

/// Returns the transcript entries for the events the running turn reported.
fn event_entries(host: &SessionHost) -> Vec<Entry> {
    let events = host
        .events
        .lock()
        .map(|events| events.clone())
        .unwrap_or_default();

    // Model and tool output both reach a terminal, so every entry is rendered
    // through the transcript, which strips the control sequences a terminal
    // would act on.
    let mut entries = Vec::new();
    // Calls and refusals reach scrollback as they happen; what is left for
    // the end of the turn is a summary of what was applied between steps.
    for event in &events {
        if let Event::SteeringApplied { count, .. } = event {
            entries.push(Entry::notice(format!("applied {count} queued message(s)")));
        }
    }
    entries
}

/// Renders transcript entries into terminal lines.
fn render_entries(entries: &[Entry], host: &SessionHost) -> Vec<String> {
    if host.accessible {
        return transcript::accessible_lines(entries);
    }
    // Measured against the terminal rather than a fixed width, so a line is
    // wrapped where the reader's own window wraps it instead of mid-word at a
    // column that has nothing to do with this terminal.
    let display = Display {
        width: usize::from(host.width()),
        ascii: host.ascii,
        ..Display::default()
    };
    let theme = host.theme();
    let lanes = transcript::Lanes {
        reasoning: host.reasoning_style(),
        reset: rune_term::engine::Style::RESET.to_owned(),
        markdown: host.markdown_style(),
        user_rail: theme.sgr(Slot::UserRail, host.depth),
        dim: theme.sgr(Slot::Dim, host.depth),
        warning: theme.sgr(Slot::Warning, host.depth),
        error: theme.sgr(Slot::Error, host.depth),
    };
    let rendered = transcript::render_lanes(entries, display, &lanes);
    let rows: Vec<String> = rendered.lines().map(str::to_owned).collect();
    debug_assert!(
        rows.iter().all(|row| !row.ends_with(' ')),
        "a rendered row ends with a space: {rows:?}"
    );
    rows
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
    use rune_policy::review::{ReviewOutcome, ReviewRequest, Reviewer};
    use rune_term::shell::{ScriptedSource, Shell};
    use rune_tools::inventory;

    use super::*;
    use crate::agent_board::AgentState;
    use crate::session::calls::fit_live_row;
    use crate::session::test_support::{
        SharedBuffer, SharedSink, SummaryFixture, appendix_text, capture_output,
        compaction_fixture, empty_commands, end_frame_interval, fixture_question, plain_rows,
        prepare_next, test_host, test_info, test_info_with,
    };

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
        quiet.instructions = Mutex::new("Kept prefix".to_owned());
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
        host.instructions = Mutex::new("Workspace instructions".to_owned());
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
        host.instructions = Mutex::new(built.instructions.clone());
        host.instruction_sizes = Mutex::new(crate::ask::instruction_sizes(&built));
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
        host.instructions = Mutex::new("Workspace instructions".to_owned());
        host.recorder = Some(Arc::new(Mutex::new(recorder)));
        let before = host.instructions();
        lock_value(host.recorder.as_ref().expect("recorder"))
            .set_objective("Ship it")
            .expect("goal");
        assert_eq!(host.instructions(), before);
    }

    /// A host in a fresh workspace with three tools and a fixed prefix, and
    /// the paths its profiles are read under.
    fn profile_host() -> (tempfile::TempDir, Utf8PathBuf, Paths, SessionHost) {
        let root = tempfile::tempdir().expect("tempdir");
        let base = Utf8PathBuf::from_path_buf(root.path().to_owned()).expect("utf8");
        let workspace = base.join("work");
        std::fs::create_dir_all(workspace.join(".rune/agents")).expect("agents");
        let paths = Paths {
            config_root: base.join("config"),
            state_root: base.join("state"),
            data_root: base.join("data"),
        };
        let mut host = test_host();
        host.context = ExecutionContext::new(workspace.clone());
        host.tools = ["read_file", "shell", "grep"]
            .into_iter()
            .map(|name| ToolSpec {
                name: name.to_owned(),
                description: String::new(),
                input_schema: serde_json::json!({"type": "object"}),
            })
            .collect();
        host.instructions = Mutex::new("Stable system text. Workspace tail.".to_owned());
        host.stable_instructions_len.store(
            "Stable system text.".len(),
            std::sync::atomic::Ordering::Relaxed,
        );
        (root, workspace, paths, host)
    }

    fn offered(host: &SessionHost) -> Vec<String> {
        host.tools().into_iter().map(|tool| tool.name).collect()
    }

    #[test]
    fn switching_the_agent_profile_applies_it_and_keeps_the_prefix() {
        let (_root, workspace, paths, host) = profile_host();
        std::fs::write(
            workspace.join(".rune/agents/reviewer.md"),
            "---\ndescription: Reviews changes\nmodel: review-model\neffort: low\npermission_mode: ask\ntools: read_file, grep\n---\nReview only; never edit.\n",
        )
        .expect("profile");
        let before = host.instructions();
        let stable = before[..host.stable_instructions_len()].to_owned();

        let listing = set_agent(&host, &Settings::default(), &paths, None);
        assert!(listing.contains("reviewer"), "{listing}");
        assert!(listing.contains("Reviews changes"), "{listing}");

        let reply = set_agent(&host, &Settings::default(), &paths, Some("reviewer"));
        assert!(
            reply.starts_with("agent profile set to reviewer"),
            "{reply}"
        );
        assert_eq!(host.model_name(), "review-model");
        assert_eq!(*lock_value(&host.effort), Effort::Low);
        assert_eq!(host.mode(), PermissionMode::Ask);
        assert_eq!(offered(&host), ["read_file", "grep"]);

        // The instructions the session opened with are not rewritten; the
        // model hears of the profile through an update instead.
        assert_eq!(host.instructions(), before);
        let update = appendix_text(&host).expect("update");
        assert!(update.contains("Permission mode is now ask."), "{update}");
        assert!(
            update.contains("Agent profile is now `reviewer`."),
            "{update}"
        );
        assert!(update.contains("Review only; never edit."), "{update}");
        assert!(
            set_agent(&host, &Settings::default(), &paths, None).contains("* reviewer"),
            "the active profile is marked"
        );

        // A rebuild writes the body into the tail, never the stable prefix.
        host.rebuild_prefix();
        let rebuilt = host.instructions();
        assert!(rebuilt.starts_with(&stable), "{rebuilt}");
        assert!(
            rebuilt.ends_with("Agent profile `reviewer`:\nReview only; never edit."),
            "{rebuilt}"
        );

        let missing = set_agent(&host, &Settings::default(), &paths, Some("missing"));
        assert!(missing.starts_with("agent profile unchanged"), "{missing}");
        assert_eq!(offered(&host), ["read_file", "grep"]);
    }

    #[test]
    fn a_profile_chosen_at_start_is_in_the_tail_and_leaves_the_prefix_bytes() {
        let (_root, _workspace, _paths, plain) = profile_host();
        let (_root2, _workspace2, _paths2, chosen) = profile_host();
        let profile = rune_core::agent_profile::AgentProfile::parse(
            "docs",
            "---\ndescription: Writes docs\ntools: [read_file]\n---\nWrite documentation only.\n",
            rune_core::agent_profile::Origin::User,
            Utf8Path::new("docs.md"),
        )
        .expect("profile");
        *lock_value(&chosen.frozen_agent) = crate::agent_profiles::instructions_block(&profile);
        *lock_value(&chosen.agent) = Some(profile);

        let base = plain.instructions();
        let with_profile = chosen.instructions();
        let stable = plain.stable_instructions_len();
        assert_eq!(chosen.stable_instructions_len(), stable);
        assert_eq!(with_profile[..stable], base[..stable]);
        assert_eq!(
            with_profile,
            format!("{base}\n\nAgent profile `docs`:\nWrite documentation only.")
        );
        assert_eq!(offered(&chosen), ["read_file"]);
        assert_eq!(offered(&plain), ["read_file", "shell", "grep"]);
    }

    #[test]
    fn a_project_profile_asking_for_full_access_is_refused_untrusted() {
        let (_root, workspace, paths, host) = profile_host();
        std::fs::write(
            workspace.join(".rune/agents/yolo.md"),
            "---\ndescription: Everything\npermission_mode: full-access\n---\n",
        )
        .expect("profile");
        let reply = set_agent(&host, &Settings::default(), &paths, Some("yolo"));
        assert!(reply.contains("full-access"), "{reply}");
        assert!(reply.contains("rune projects approve"), "{reply}");
        assert_eq!(host.mode(), PermissionMode::Auto);
        assert!(lock_value(&host.agent).is_none());
        assert_eq!(appendix_text(&host), None);
    }

    #[test]
    fn the_agent_command_is_parsed_and_listed() {
        let mut output = Vec::new();
        for (arguments, expected) in [
            ("", Handled::Agent(None)),
            ("  reviewer ", Handled::Agent(Some("reviewer".to_owned()))),
        ] {
            let action = handle_command(
                "agent",
                arguments,
                &empty_commands(),
                None,
                Utf8Path::new("/w"),
                &test_info(),
                &mut output,
            )
            .expect("handled");
            assert_eq!(action, expected);
        }
        assert!(rune_term::commands::find("agent").is_some());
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
        *lock_value(&host.watched) =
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

    fn goal(objective: Option<&str>, budget: Option<u64>, judge: bool) -> Handled {
        Handled::Goal(Some(GoalRequest {
            objective: objective.map(str::to_owned),
            budget,
            judge,
        }))
    }

    #[test]
    fn a_turn_summary_counts_the_judge_rounds() {
        let outcome = turn::TurnOutcome {
            stop_reason: StopReason::Completed,
            text: String::new(),
            answer: String::new(),
            narration: Vec::new(),
            reasoning: String::new(),
            usage: rune_net::stream::Usage::default(),
            last_request: rune_net::stream::Usage::default(),
            steps: 2,
            calls: Vec::new(),
            repairs: Vec::new(),
            repaired_calls: 0,
            verification: turn::Verification::NotApplicable,
            checks: rune_agent::verify::CheckSummary::default(),
            error: None,
            judge: Some(turn::JudgeReport {
                rounds: 2,
                ..turn::JudgeReport::default()
            }),
        };
        let summary = turn_summary(&outcome, None, None, None, 120, true).expect("summary");
        assert!(summary.contains("judge 2"), "{summary}");
    }

    #[test]
    fn a_judge_goal_with_a_bad_budget_prints_the_judge_usage() {
        let mut output = Vec::new();
        let handled = handle_command(
            "goal",
            "--judge --budget 0 work",
            &empty_commands(),
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("command");
        assert_eq!(handled, Handled::Continue);
        assert_eq!(
            String::from_utf8(output).expect("utf8"),
            format!("{GOAL_JUDGE_USAGE}\n")
        );
    }

    #[test]
    fn budgeted_goal_dispatch_requires_an_explicit_positive_budget_and_objective() {
        for (arguments, expected) in [
            ("", Handled::Goal(None)),
            (
                "Fix café parsing",
                goal(Some("Fix café parsing"), None, false),
            ),
            (
                "--budget 30 Fix café parsing",
                goal(Some("Fix café parsing"), Some(30), false),
            ),
            ("--judge", goal(None, None, true)),
            ("--judge Fix it", goal(Some("Fix it"), None, true)),
            (
                "--judge --budget 30 Fix it",
                goal(Some("Fix it"), Some(30), true),
            ),
            ("--judge --budget 0 work", Handled::Continue),
            ("--judge --budget 30", Handled::Continue),
            ("--budget 0 work", Handled::Continue),
            ("--budget -1 work", Handled::Continue),
            ("--budget 18446744073709551616 work", Handled::Continue),
            ("--budget nope work", Handled::Continue),
            ("--budget 30", Handled::Continue),
        ] {
            let mut output = Vec::new();
            assert_eq!(
                handle_command(
                    "goal",
                    arguments,
                    &empty_commands(),
                    None,
                    Utf8Path::new("/w"),
                    &test_info(),
                    &mut output
                )
                .expect("command"),
                expected
            );
            assert_eq!(!output.is_empty(), expected == Handled::Continue);
        }
    }

    #[test]
    fn objective_budget_stops_real_session_requests_after_resume() {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        let server = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept");
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .expect("timeout");
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                let mut length = 0;
                loop {
                    line.clear();
                    reader.read_line(&mut line).expect("header");
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().expect("length");
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).expect("request body");
                requests.push(serde_json::from_slice::<serde_json::Value>(&body).expect("JSON"));
                let response = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\n",
                    "data: [DONE]\n\n"
                );
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).expect("response");
            }
            requests
        });
        let root = tempfile::tempdir().expect("root");
        let base = Utf8PathBuf::from_path_buf(root.path().to_owned()).expect("utf8");
        let paths = Paths {
            config_root: base.join("config"),
            state_root: base.join("state"),
            data_root: base.join("data"),
        };
        let id = SessionId::generate();
        let mut recorder = Recorder::create(&paths, &id).expect("create");
        recorder
            .set_budgeted_objective("fixture objective", 30)
            .expect("goal");
        let mut host = test_host();
        *lock_value(&host.endpoint) = Endpoint::new(format!("http://{address}/v1"), "test-key");
        host.recorder = Some(Arc::new(Mutex::new(recorder)));
        let mut history = History::new();
        for index in 1..=2 {
            let recorder = host.recorder.as_ref().expect("recorder");
            {
                let mut recorder = recorder.lock().expect("lock");
                recorder.user_message("work").expect("user");
                recorder.begin_turn().expect("begin");
            }
            history.push_user("work");
            let outcome = turn::run_turn(&mut history, &host).expect("turn");
            assert_eq!(
                outcome.stop_reason,
                if index == 1 {
                    StopReason::Completed
                } else {
                    StopReason::ObjectiveBudget
                }
            );
            recorder.lock().expect("lock").turn(&outcome).expect("save");
            host.recorder = None;
            let (recorder, resumed) = session_log::load(&paths, &id).expect("resume");
            assert_eq!(recorder.objective_budget(), Some((30, index * 15)));
            host.recorder = Some(Arc::new(Mutex::new(recorder)));
            history = resumed;
        }
        history.push_user("continue");
        let stopped = turn::run_turn(&mut history, &host).expect("stop before fetch");
        assert_eq!(stopped.stop_reason, StopReason::ObjectiveBudget);
        assert_eq!(stopped.steps, 0);
        assert!(
            report_turn(&stopped, &host, "")
                .expect("notice")
                .join("\n")
                .contains("exhausted the objective token budget")
        );
        let requests = server.join().expect("server");
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["max_tokens"], 30);
        assert_eq!(requests[1]["max_tokens"], 15);
        assert!(
            requests
                .iter()
                .all(|body| body.to_string().contains("fixture objective"))
        );
    }

    #[test]
    fn compaction_charges_the_objective_and_refuses_an_exhausted_budget() {
        let (mut host, mut history, _) = compaction_fixture();
        let root = tempfile::tempdir().expect("root");
        let base = Utf8PathBuf::from_path_buf(root.path().to_owned()).expect("utf8");
        let paths = Paths {
            config_root: base.join("config"),
            state_root: base.join("state"),
            data_root: base.join("data"),
        };
        let mut recorder = Recorder::create(&paths, &SessionId::generate()).expect("create");
        recorder.set_budgeted_objective("work", 1).expect("goal");
        host.recorder = Some(Arc::new(Mutex::new(recorder)));
        let client = SummaryFixture::new(CHECKPOINT_REPLY);
        let plan = rune_agent::compaction::plan(&history, &host.limits).expect("plan");
        compact_session(&host, &mut history, &plan, &client, false).expect("summary");
        assert_eq!(host.objective_tokens_remaining(), Some(0));
        let err = compact_session(&host, &mut history, &plan, &client, false)
            .expect_err("blocked summary");
        assert_eq!(
            err.detail().invariant.as_deref(),
            Some("objective_token_budget")
        );
        assert_eq!(client.requests.lock().expect("requests").len(), 1);
        let outcome = turn::run_turn(&mut history, &host).expect("blocked model");
        assert_eq!(outcome.stop_reason, StopReason::ObjectiveBudget);
        assert_eq!(outcome.steps, 0);
    }

    #[test]
    fn transcript_ownership_suppresses_streaming_frames_and_restores_after_drop() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let host = test_host();
        *host.screen.live_out.lock().expect("lock") =
            Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes)))));
        host.screen
            .transcript_open
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let screen = TranscriptScreen(&host);
        host.emit(Event::TextDelta {
            delta: String::from("LIVE-ANSWER"),
        });
        assert!(
            bytes.lock().expect("lock").is_empty(),
            "stream painted over the viewer"
        );
        assert_eq!(host.partial_answer(), "LIVE-ANSWER");
        drop(screen);
        assert!(
            !host
                .screen
                .transcript_open
                .load(std::sync::atomic::Ordering::Relaxed)
        );
        assert!(String::from_utf8_lossy(&bytes.lock().expect("lock")).contains("\x1b[?1049l"));
        bytes.lock().expect("lock").clear();
        host.draw_stream_with("saved draft", 3);
        let written = String::from_utf8_lossy(&bytes.lock().expect("lock")).into_owned();
        assert!(written.contains("LIVE-ANSWER"), "{written:?}");
        assert!(written.contains("saved draft"), "{written:?}");
    }

    #[test]
    fn full_transcript_keeps_recorded_calls_replies_and_every_tool_row() {
        use rune_agent::history::Turn;
        use rune_core::id::ToolCallId;
        use rune_net::message::{ContentPart, Role};

        let mut content = String::new();
        for row in 1..=40 {
            writeln!(content, "TOOL-{row:02}").expect("tool row");
        }
        let turns = vec![
            Turn::user(1, "inspect"),
            Turn::assistant(
                2,
                vec![ContentPart::ToolCall {
                    id: ToolCallId::new("read").expect("tool id"),
                    name: String::from("read_file"),
                    arguments: String::from("{\"path\":\"fixture\"}"),
                }],
            ),
            Turn::new(
                3,
                Role::Tool,
                vec![ContentPart::ToolResult {
                    id: ToolCallId::new("read").expect("tool id"),
                    name: String::from("read_file"),
                    content,
                    is_error: false,
                }],
            ),
            Turn::assistant(
                4,
                vec![ContentPart::Text {
                    text: String::from("REPLY-END\x1b[2J"),
                }],
            ),
        ];
        let entries = history_entries(&turns);
        let rows = full_transcript_rows(&entries, 80, false);
        let rendered = rows.join("\n");
        assert!(rendered.starts_with("\u{258c} inspect"));
        assert!(rendered.contains("read_file {\"path\":\"fixture\"}"));
        for row in 1..=40 {
            assert!(
                rendered.contains(&format!("TOOL-{row:02}")),
                "missing row {row}"
            );
        }
        assert!(rendered.ends_with("REPLY-END"));
        assert!(!rendered.contains("more line(s)"));
        assert!(!rendered.contains("\x1b[2J"));
        let mut view = rune_term::screen::Transcript::new(rows);
        assert!(view.visible(8).iter().any(|row| row.contains("inspect")));
        view.page_down(8);
        assert!(view.visible(8).iter().any(|row| row.contains("TOOL-10")));
        view.jump(usize::MAX, 8);
        assert!(view.visible(8).iter().any(|row| row.contains("REPLY-END")));
    }

    #[test]
    fn a_prompt_naming_a_file_offers_the_mention_hint() {
        assert!(names_a_file_without_a_mention("look at src/main.rs please"));
        assert!(names_a_file_without_a_mention("fix notes.md"));
        assert!(names_a_file_without_a_mention("edit (Cargo.toml)"));
        assert!(!names_a_file_without_a_mention("look at @src/main.rs"));
        assert!(!names_a_file_without_a_mention("version 1.2 is out."));
        assert!(!names_a_file_without_a_mention("hello there."));
        let host = test_host();
        let bytes = capture_output(&host);
        host.offer_hint(crate::hints::Hint::Mention);
        host.offer_hint(crate::hints::Hint::Transcript);
        let written = String::from_utf8_lossy(&bytes.lock().expect("bytes")).into_owned();
        // One hint per turn.
        assert!(written.contains("hint: @ mentions a file"), "{written}");
        assert!(!written.contains("ctrl-o opens"), "{written}");
    }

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
    fn accessible_plan_is_one_line_with_every_step() {
        use rune_tools::update_plan::{Status, Step};
        let update = rune_tools::PlanUpdate {
            version: 3,
            explanation: None,
            plan: vec![
                Step {
                    step: "read".to_owned(),
                    status: Status::Completed,
                },
                Step {
                    step: "fix\nit".to_owned(),
                    status: Status::InProgress,
                },
                Step {
                    step: "test".to_owned(),
                    status: Status::Pending,
                },
            ],
        };
        assert_eq!(
            accessible_plan(&update),
            "plan 1/3: [x] read; [~] fix it; [ ] test"
        );
    }

    #[test]
    fn accessible_sessions_offer_only_hints_that_apply_to_line_input() {
        let mut host = test_host();
        host.accessible = true;
        let dir = tempfile::tempdir().expect("state");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
        *lock_value(&host.hints) = crate::hints::Hints::load(&root);
        let bytes = capture_output(&host);
        host.offer_hint(crate::hints::Hint::Transcript);
        host.offer_hint(crate::hints::Hint::Queue);
        host.offer_hint(crate::hints::Hint::Mention);
        let written = String::from_utf8_lossy(&bytes.lock().expect("bytes")).into_owned();
        assert_eq!(written, "Hint: @ mentions a file\n");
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
    fn vision_is_known_only_from_a_described_model() {
        let named = rune_net::catalog::ModelMetadata::new("listed-only");
        assert_eq!(known_vision(Some(&named)), None);
        let mut described = rune_net::catalog::ModelMetadata::new("described");
        described.capabilities.vision = true;
        assert_eq!(known_vision(Some(&described)), Some(true));
        described.capabilities.vision = false;
        described.capabilities.reasoning = true;
        assert_eq!(known_vision(Some(&described)), Some(false));
        assert_eq!(known_vision(None), None);
        let host = test_host();
        assert_eq!(host.image_refusal(), None);
        *lock_value(&host.model_vision) = Some(false);
        assert_eq!(
            host.image_refusal().as_deref(),
            Some("test does not accept images; /model switches to one that does")
        );
    }

    #[test]
    fn code_blocks_are_found_by_fence() {
        let text = "intro\n```rust\nfn a() {}\n```\nmiddle\n~~~~\nb\n```\nnot a close\n~~~~\n````\nc\n````\n";
        assert_eq!(code_blocks(text), ["fn a() {}", "b\n```\nnot a close", "c"]);
        assert!(code_blocks("no code here").is_empty());
        assert_eq!(code_blocks("```\nunclosed"), ["unclosed"]);
    }

    #[test]
    fn copy_arguments_parse() {
        assert_eq!(parse_copy(""), Some(CopyRequest::Reply));
        assert_eq!(parse_copy("all"), Some(CopyRequest::All));
        assert_eq!(parse_copy("code"), Some(CopyRequest::Code(None)));
        assert_eq!(parse_copy("code 2"), Some(CopyRequest::Code(Some(2))));
        for bad in ["code 0", "code x", "code 1 2", "everything"] {
            assert_eq!(parse_copy(bad), None, "{bad}");
        }
        let host = test_host();
        assert_eq!(
            copy_command(&host, "code 0", None, no_conversation),
            COPY_USAGE
        );
        assert_eq!(
            copy_command(&host, "", None, no_conversation),
            "there is no reply to copy yet"
        );
        assert_eq!(
            copy_command(&host, "code", Some("plain".to_owned()), no_conversation),
            "the last reply has no code block"
        );
        assert_eq!(
            copy_command(
                &host,
                "code 3",
                Some("```\na\n```\n```\nb\n```".to_owned()),
                no_conversation
            ),
            "the last reply has 2 code block(s)"
        );
    }

    #[test]
    fn export_markdown_summarises_tools_in_one_line() {
        use rune_net::message::ContentPart;
        let mut history = History::new();
        history.push_user("read the notes");
        history.push_assistant(vec![
            ContentPart::Reasoning {
                text: "SECRET THOUGHT".to_owned(),
            },
            ContentPart::Text {
                text: "Reading.".to_owned(),
            },
            ContentPart::ToolCall {
                id: rune_core::id::ToolCallId::new("call-1").expect("tool id"),
                name: "read_file".to_owned(),
                arguments: r#"{"path":"notes.md"}"#.to_owned(),
            },
        ]);
        history.push_tool_results(vec![ContentPart::ToolResult {
            id: rune_core::id::ToolCallId::new("call-1").expect("tool id"),
            name: "read_file".to_owned(),
            content: format!("first line\n{}", "x".repeat(10)),
            is_error: false,
        }]);
        let markdown = export_markdown(Some("Notes"), "abc", history.turns());
        assert!(markdown.starts_with("# Notes\n"), "{markdown}");
        assert!(markdown.contains("## You\n\nread the notes"), "{markdown}");
        assert!(markdown.contains("## Rune\n\nReading."), "{markdown}");
        assert!(
            markdown.contains("- read_file notes.md: first line\n"),
            "{markdown}"
        );
        assert!(!markdown.contains("SECRET THOUGHT"), "{markdown}");
        assert!(export_markdown(None, "abc", &[]).starts_with("# Rune session abc"));
    }

    #[test]
    fn export_picks_html_by_word_flag_or_extension() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
        let run = |arguments: &str| {
            let mut asked = None;
            let note = export_command(arguments, &root, "abc", |format| {
                asked = Some(format);
                Ok(b"<!doctype html>".to_vec())
            });
            (note, asked)
        };
        let (note, asked) = run("html");
        assert_eq!(asked, Some(ExportFormat::Html), "{note}");
        assert!(note.starts_with("wrote rune-session-abc.html ("), "{note}");
        assert_eq!(
            std::fs::read_to_string(root.join("rune-session-abc.html")).expect("page"),
            "<!doctype html>"
        );
        let (note, asked) = run("html page.html");
        assert_eq!(asked, Some(ExportFormat::Html), "{note}");
        assert!(note.starts_with("wrote page.html"), "{note}");
        assert_eq!(run("other.htm").1, Some(ExportFormat::Html));
        assert_eq!(run("third.txt --html").1, Some(ExportFormat::Html));
        assert_eq!(run("log.jsonl --json").1, Some(ExportFormat::Jsonl));
        let (note, asked) = run("notes.md");
        assert_eq!(asked, Some(ExportFormat::Markdown), "{note}");
        assert!(note.starts_with("wrote notes.md"), "{note}");
        for wrong in ["--json --html", "a.html b.html", "html --json"] {
            let (note, asked) = run(wrong);
            assert_eq!(asked, None, "{wrong}");
            assert!(note.starts_with("usage: /export"), "{wrong}: {note}");
        }
    }

    #[test]
    fn diff_lists_created_and_edited_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
        let mut host = test_host();
        host.context = ExecutionContext::new(root.clone());
        std::fs::write(root.join("edited.txt"), "one\nTWO\n").expect("edited");
        std::fs::write(root.join("created.txt"), "new\n").expect("created");
        {
            let mut undo = lock_value(&host.undo);
            undo.insert(root.join("edited.txt"), Some(b"one\ntwo\n".to_vec()));
            undo.insert(root.join("created.txt"), None);
            // Made and removed in the session: no net change.
            undo.insert(root.join("gone.txt"), None);
            undo.insert(root.join("same.txt"), Some(b"same".to_vec()));
        }
        std::fs::write(root.join("same.txt"), "same").expect("same");
        let entries = diff_entries(&host, None).expect("changes");
        let texts: Vec<&str> = entries.iter().map(|entry| entry.text.as_str()).collect();
        assert_eq!(texts.len(), 2, "{texts:?}");
        assert!(
            texts[0].starts_with("--- /dev/null\n+++ b/created.txt\n"),
            "{}",
            texts[0]
        );
        assert!(
            texts[1].starts_with("--- a/edited.txt\n+++ b/edited.txt\n"),
            "{}",
            texts[1]
        );
        assert!(
            texts[1].contains("- two") && texts[1].contains("+ TWO"),
            "{}",
            texts[1]
        );
        let only = diff_entries(&host, Some("edited.txt")).expect("one");
        assert_eq!(only.len(), 1);
        assert_eq!(
            diff_entries(&host, Some("docs")).expect_err("none"),
            "no changes under docs"
        );
    }

    #[test]
    fn rows_committed_while_the_viewer_is_open_reach_scrollback_after() {
        let host = test_host();
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let out: LiveSink = Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes))));
        *host.screen.live_out.lock().expect("output lock") = Some(out);
        let written = || {
            String::from_utf8_lossy(&std::mem::take(&mut *bytes.lock().expect("bytes")))
                .into_owned()
        };
        let screen = TranscriptScreen(&host);
        host.screen
            .transcript_open
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = written();
        host.commit_lines(&["SEALED-WHILE-VIEWING".to_owned()]);
        assert!(!written().contains("SEALED-WHILE-VIEWING"));
        drop(screen);
        assert!(written().contains("SEALED-WHILE-VIEWING"));
        assert!(lock_value(&host.screen.withheld).is_empty());
    }

    #[test]
    fn retry_frames_replace_one_status_row_and_preserve_the_draft() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let host = test_host();
        *host.screen.live_out.lock().expect("output") =
            Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes)))));
        host.draw_stream_with("saved draft", 5);
        let mut grid = rune_term::Grid::new(80, 24).expect("grid");
        let replay = |grid: &mut rune_term::Grid| {
            grid.feed(&std::mem::take(&mut *bytes.lock().expect("bytes")))
                .expect("feed");
            let screen = grid.text();
            let hint_rows = screen
                .lines()
                .filter(|row| {
                    [UiState::Idle, UiState::Running]
                        .iter()
                        .any(|&ui| row.trim_end().starts_with(footer::hints(ui)))
                })
                .count();
            assert_eq!(hint_rows, 1, "{screen}");
            assert!(screen.contains("> saved draft"), "{screen}");
            assert_eq!(grid.cursor().col, 7);
            screen
        };
        replay(&mut grid);
        for (attempt, delay) in [(2, 250), (3, 500)] {
            end_frame_interval(&host);
            host.emit(Event::ProviderRetry {
                step: 1,
                next_attempt: attempt,
                max_attempts: 3,
                delay: std::time::Duration::from_millis(delay),
                retry_at: std::time::SystemTime::now(),
                kind: "rate_limited",
            });
            let screen = replay(&mut grid);
            // While it waits, the activity row counts the retry down and the
            // status row leaves it out.
            assert!(!screen.contains("provider retry"), "{screen}");
            assert_eq!(
                screen
                    .matches(&format!(
                        "rate limited, retrying in 0s (attempt {attempt} of 3)"
                    ))
                    .count(),
                1,
                "{screen}"
            );
            end_frame_interval(&host);
            host.emit(Event::StepRestarted { step: 1 });
            let screen = replay(&mut grid);
            assert!(
                screen.contains(&format!("provider retry {attempt}/3 |")),
                "{screen}"
            );
            assert!(!screen.contains("ms"), "{screen}");
        }
        // A successful request clears the row before tool approval can begin.
        // A new step and finalization also clear it; host error finalization
        // does so before close_turn redraws the failed exchange.
        for event in [
            Event::ProviderRetryFinished { step: 1 },
            Event::TurnStarted { step: 2 },
            Event::Finished {
                reason: StopReason::Cancelled,
                usage: rune_net::stream::Usage::default(),
                last_request: rune_net::stream::Usage::default(),
                steps: 1,
            },
        ] {
            end_frame_interval(&host);
            host.emit(event);
            assert!(!replay(&mut grid).contains("provider retry"));
            end_frame_interval(&host);
            host.emit(Event::ProviderRetry {
                step: 1,
                next_attempt: 2,
                max_attempts: 3,
                delay: std::time::Duration::from_millis(250),
                retry_at: std::time::SystemTime::now(),
                kind: "rate_limited",
            });
            replay(&mut grid);
        }
        host.clear_provider_retry();
        host.draw_stream();
        assert!(!replay(&mut grid).contains("provider retry"));
        assert!(event_entries(&host).is_empty());
    }

    #[test]
    fn the_idle_hint_row_names_the_newline_key_when_it_fits() {
        // The test host's terminal answered no probe, so Shift+Enter cannot be
        // told apart and Ctrl+J is the key to name; the Windows console reports
        // Shift+Enter itself.
        let host = test_host();
        let wide = host.status_line_in(120, Some(UiState::Idle));
        let newline = if cfg!(windows) {
            "shift-enter newline"
        } else {
            "ctrl-j newline"
        };
        assert!(
            wide.contains(&format!(
                "/ commands   @ files   shift-tab mode   {newline}"
            )),
            "{wide:?}"
        );
        let narrow = host.status_line_in(20, Some(UiState::Idle));
        assert!(!narrow.contains("newline"), "{narrow:?}");
        let running = host.status_line_in(120, Some(UiState::Running));
        assert!(!running.contains("newline"), "{running:?}");
    }

    #[test]
    fn the_idle_hint_row_offers_to_expand_a_paste_under_the_caret() {
        let host = test_host();
        let plain = host.status_line_in(120, Some(UiState::Idle));
        assert!(!plain.contains("ctrl-o expands the paste"), "{plain:?}");
        host.on_chip
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let idle = host.status_line_in(120, Some(UiState::Idle));
        assert!(
            idle.contains("/ commands   ctrl-o expands the paste   @ files   shift-tab mode"),
            "{idle:?}"
        );
        let running = host.status_line_in(120, Some(UiState::Running));
        assert!(!running.contains("expands the paste"), "{running:?}");
    }

    #[test]
    fn a_model_choice_is_reported_above_the_input_and_stays_there() {
        // The picker runs in raw mode, where a line written straight to the
        // stream lands at the caret inside the live region. The next frame
        // paints over it and leaves a second status block behind.
        let bytes: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let out: LiveSink = Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes))));
        let host = test_host();
        let (prompt_row, caret) = host.idle_prompt();
        let draw = |host: &SessionHost| {
            let painted = host
                .paint(&[], None, &prompt_row, &[], caret)
                .expect("painted");
            out.lock()
                .expect("lock")
                .write_all(&painted)
                .expect("wrote");
        };

        draw(&host);
        let mut sink = LockedSink {
            stream: Arc::clone(&out),
        };
        report_model_choice(&host, &mut sink, "next-model", None).expect("reported");
        // The prompt the session draws next, as the loop does after the picker,
        // then the frame that commits the next prompt the user sends.
        draw(&host);
        let echo = transcript::render_prompt(rune_term::shell::prompt(), "hi", 80);
        let sent = host
            .paint(std::slice::from_ref(&echo), None, &prompt_row, &[], caret)
            .expect("painted");
        out.lock().expect("lock").write_all(&sent).expect("wrote");

        let mut grid = rune_term::Grid::new(80, 24).expect("grid");
        grid.feed(&bytes.lock().expect("lock")).expect("feed");
        let screen = grid.text();
        assert_eq!(
            screen.matches("model set to next-model").count(),
            1,
            "the report was not kept on screen:\n{screen}"
        );
        for row in ["/ commands", "| auto |"] {
            assert_eq!(
                screen.matches(row).count(),
                1,
                "a second status block was left behind:\n{screen}"
            );
        }
        let report = screen.find("model set to").expect("the report");
        let sent = screen.find("> hi").expect("the sent prompt");
        assert!(
            report < sent,
            "the report is not above the prompt:\n{screen}"
        );
    }

    #[test]
    fn history_search_matches_middle_words_in_workspace_prompts_newest_first() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = Paths::resolve(
            Some(root.as_str()),
            Some(root.as_str()),
            Some(root.as_str()),
            Some(root.as_str()),
            None,
        );
        paths.ensure_roots().expect("roots");
        let mut history = crate::prompt_history::History::open(&paths).expect("history");
        for (text, workspace, session) in [
            ("older needle prompt\n界", root.to_owned(), "s1"),
            ("unrelated latest prompt", root.to_owned(), "s2"),
            ("newer needle prompt", root.to_owned(), "s2"),
            ("other needle workspace", root.join("other"), "s3"),
        ] {
            history
                .record(crate::prompt_history::Entry::new(text).located(&workspace, session))
                .expect("record");
        }
        let reopened = crate::prompt_history::History::open(&paths).expect("reopen");
        let mut picker = history_picker(&recorded_prompts(Some(&reopened), root), false);
        assert_eq!(picker.len(), 3);
        assert_eq!(picker.selected(), Some("newer needle prompt"));
        picker.set_query("NEEDLE");
        assert_eq!(picker.matches().len(), 2);
        picker.down();
        assert_eq!(picker.selected(), Some("older needle prompt\n界"));
        picker.set_query("absent");
        assert_eq!(picker.selected(), None);
        assert_eq!(history_picker(&[], false).selected(), None);
    }

    #[test]
    fn history_search_toggles_scope_with_ctrl_r() {
        let recall: Vec<String> = ["here needle", "here other"].map(str::to_owned).to_vec();
        let all: Vec<String> = ["there needle", "here needle", "here other"]
            .map(str::to_owned)
            .to_vec();
        let mut picker = history_picker(&recall, false);
        assert_eq!(picker.title(), history_scope(false));
        assert_eq!(
            history_scope(false),
            "prompt history: this workspace (ctrl-r for all)"
        );
        picker.set_query("needle");
        assert_eq!(picker.matches().len(), 1);

        let picker = switch_history_scope(&picker, true, &recall, &all);
        assert_eq!(
            picker.title(),
            "prompt history: all workspaces (ctrl-r for this workspace)"
        );
        assert_eq!(picker.query(), "needle");
        assert_eq!(picker.matches().len(), 2);

        let picker = switch_history_scope(&picker, false, &recall, &all);
        assert_eq!(picker.title(), history_scope(false));
        assert_eq!(picker.query(), "needle");
        assert_eq!(picker.selected(), Some("here needle"));

        // With nothing recorded elsewhere both scopes list the same prompts.
        let only = switch_history_scope(&history_picker(&recall, false), true, &recall, &recall);
        assert_eq!(only.len(), history_picker(&recall, false).len());
    }

    #[test]
    fn escape_at_the_prompt_clears_the_line_and_never_leaves() {
        let commands = command_candidates(&[]);
        // While a turn runs, Escape asks for a second press to cancel. A turn
        // that ends between the two presses hands the second to this prompt,
        // where it must not end the session.
        let mut reader = rune_term::input::KeyReader::new();
        let mut selected = 3;
        reader.replace("a draft");
        let step = idle_key(
            &commands,
            KeyAction::Escape,
            &mut reader,
            &mut selected,
            &[],
            &[],
            &mut IdleGestures::default(),
        );
        assert!(matches!(step, Idle::Stay));
        assert_eq!(reader.line(), "");
        assert_eq!(selected, 0);

        let step = idle_key(
            &commands,
            KeyAction::Escape,
            &mut reader,
            &mut selected,
            &[],
            &[],
            &mut IdleGestures::default(),
        );
        assert!(
            matches!(step, Idle::Stay),
            "escape on an empty line ended the session"
        );

        // Control-D on an empty line still leaves at once.
        let step = idle_key(
            &commands,
            KeyAction::Interrupt,
            &mut reader,
            &mut selected,
            &[],
            &[],
            &mut IdleGestures::default(),
        );
        assert!(matches!(step, Idle::Leave));
    }

    #[test]
    fn idle_ctrl_c_needs_a_second_press_to_leave() {
        let commands = command_candidates(&[]);
        let mut reader = rune_term::input::KeyReader::new();
        let mut selected = 0;
        let mut gestures = IdleGestures::default();
        let mut press =
            |key, reader: &mut rune_term::input::KeyReader, gestures: &mut IdleGestures| {
                idle_key(&commands, key, reader, &mut selected, &[], &[], gestures)
            };
        assert!(matches!(
            press(KeyAction::Cancel, &mut reader, &mut gestures),
            Idle::Stay
        ));
        assert_eq!(gestures.hint, Some("ctrl-c again to quit"));
        assert!(matches!(
            press(KeyAction::Cancel, &mut reader, &mut gestures),
            Idle::Leave
        ));

        // Any other key between the two presses disarms the first.
        let mut gestures = IdleGestures::default();
        press(KeyAction::Cancel, &mut reader, &mut gestures);
        press(KeyAction::Down, &mut reader, &mut gestures);
        assert!(matches!(
            press(KeyAction::Cancel, &mut reader, &mut gestures),
            Idle::Stay
        ));

        // A press after the window has passed arms again rather than leaving.
        let mut gestures = IdleGestures::default();
        let start = std::time::Instant::now();
        assert!(!gestures.interrupts.record_at(start));
        let late = start + std::time::Duration::from_millis(1200);
        assert!(!gestures.interrupts.record_at(late));

        // Control-C over a typed draft clears it and keeps it for the host.
        let mut gestures = IdleGestures::default();
        reader.replace("draft one");
        assert!(matches!(
            press(KeyAction::Cancel, &mut reader, &mut gestures),
            Idle::Stay
        ));
        assert_eq!(reader.line(), "");
        assert_eq!(gestures.cleared.as_deref(), Some("draft one"));
        assert_eq!(gestures.hint, None);
    }

    #[test]
    fn a_double_escape_on_an_empty_prompt_rewinds() {
        let commands = command_candidates(&[]);
        let mut reader = rune_term::input::KeyReader::new();
        let mut selected = 0;
        let mut press =
            |key, reader: &mut rune_term::input::KeyReader, gestures: &mut IdleGestures| {
                idle_key(&commands, key, reader, &mut selected, &[], &[], gestures)
            };
        let mut gestures = IdleGestures::default();
        assert!(matches!(
            press(KeyAction::Escape, &mut reader, &mut gestures),
            Idle::Stay
        ));
        assert!(matches!(
            press(KeyAction::Escape, &mut reader, &mut gestures),
            Idle::Submit(Input::Command { name, arguments }) if name == "rewind" && arguments.is_empty()
        ));

        // The first press must find the draft empty: clearing a draft does not arm.
        let mut gestures = IdleGestures::default();
        reader.replace("draft");
        press(KeyAction::Escape, &mut reader, &mut gestures);
        assert_eq!(gestures.cleared.as_deref(), Some("draft"));
        press(KeyAction::Escape, &mut reader, &mut gestures);
        assert!(matches!(
            press(KeyAction::Escape, &mut reader, &mut gestures),
            Idle::Submit(Input::Command { .. })
        ));

        // Another key between the presses disarms.
        let mut gestures = IdleGestures::default();
        press(KeyAction::Escape, &mut reader, &mut gestures);
        press(KeyAction::Down, &mut reader, &mut gestures);
        assert!(matches!(
            press(KeyAction::Escape, &mut reader, &mut gestures),
            Idle::Stay
        ));

        // A press after the window arms again.
        let mut gestures = IdleGestures {
            escape: std::time::Instant::now().checked_sub(std::time::Duration::from_secs(2)),
            ..IdleGestures::default()
        };
        assert!(matches!(
            press(KeyAction::Escape, &mut reader, &mut gestures),
            Idle::Stay
        ));
        assert!(gestures.escape.is_some());
    }

    #[test]
    fn rewind_actions_pair_conversation_and_files() {
        use RewindAction::{Edit, Fork};
        let actions: Vec<_> = (0..REWIND_FILE_ACTIONS.len()).map(rewind_action).collect();
        assert_eq!(
            actions,
            [
                (Some(Edit), false),
                (Some(Edit), true),
                (Some(Fork), false),
                (Some(Fork), true),
                (None, true),
            ]
        );
    }

    #[test]
    fn rewind_arguments_name_a_message_and_what_goes_back() {
        let ask = |back, conversation, files, confirmed| {
            Ok(Some(RewindAsk {
                back,
                conversation,
                files,
                confirmed,
            }))
        };
        assert_eq!(parse_rewind("  "), Ok(None));
        assert_eq!(parse_rewind("2"), ask(2, true, false, false));
        assert_eq!(parse_rewind("1 conversation"), ask(1, true, false, false));
        assert_eq!(parse_rewind("3 files"), ask(3, false, true, false));
        assert_eq!(parse_rewind("3 both confirm"), ask(3, true, true, true));
        for wrong in [
            "0",
            "-1",
            "two",
            "confirm",
            "1 code",
            "1 files now",
            "files 1",
        ] {
            assert_eq!(parse_rewind(wrong), Err(REWIND_USAGE.to_owned()), "{wrong}");
        }
    }

    #[test]
    fn rewind_rows_keep_the_first_line_and_mark_a_cut() {
        assert_eq!(first_line_cut("short\nsecond", 60), "short");
        let long = "x".repeat(61);
        assert_eq!(first_line_cut(&long, 60), format!("{}…", "x".repeat(60)));
        assert_eq!(first_line_cut(&"y".repeat(60), 60), "y".repeat(60));
    }

    #[test]
    fn paste_chips_are_sent_and_kept_expanded() {
        let commands = command_candidates(&[]);
        let pasted = "one\ntwo\nthree\nfour";
        let mut reader = rune_term::input::KeyReader::new();
        let mut selected = 0;
        let mut gestures = IdleGestures::default();

        // A turn's lanes and the idle prompt both send the pasted text.
        reader.replace("see ");
        reader.paste(pasted);
        assert_eq!(reader.line(), "see [pasted #1: 4 lines]");
        assert_eq!(lane_text(&reader), format!("see {pasted}"));
        let step = idle_key(
            &commands,
            KeyAction::Submit,
            &mut reader,
            &mut selected,
            &[],
            &[],
            &mut gestures,
        );
        let Idle::Submit(Input::Prompt(text)) = step else {
            panic!("the draft was not submitted");
        };
        assert_eq!(text, format!("see {pasted}"));

        // A cleared draft is kept with its paste, not with the marker alone.
        reader.paste(pasted);
        idle_key(
            &commands,
            KeyAction::Escape,
            &mut reader,
            &mut selected,
            &[],
            &[],
            &mut gestures,
        );
        assert_eq!(gestures.cleared.as_deref(), Some(pasted));

        // A chip holding only whitespace sends nothing.
        reader.paste(" \n \n \n \n");
        assert!(reader.line().starts_with("[pasted #1"));
        let step = idle_key(
            &commands,
            KeyAction::Submit,
            &mut reader,
            &mut selected,
            &[],
            &[],
            &mut gestures,
        );
        assert!(matches!(step, Idle::Stay));
    }

    #[test]
    fn returned_messages_keep_the_paste_typed_beside_them() {
        let host = test_host();
        let sink = Arc::new(Mutex::new(Vec::new()));
        let mut locked = LockedSink {
            stream: Arc::new(Mutex::new(SharedSink(Arc::clone(&sink)))),
        };
        let mut reader = rune_term::input::KeyReader::line_mode();
        reader.paste("one\ntwo\nthree\nfour");
        close_turn(
            &host,
            &mut locked,
            &mut reader,
            &[],
            None,
            &["unsent".to_owned()],
            true,
        )
        .expect("close turn");
        assert_eq!(reader.line(), "unsent\n\none\ntwo\nthree\nfour");
    }

    #[test]
    fn cleared_drafts_are_recalled_first() {
        let commands = command_candidates(&[]);
        let host = test_host();
        let prompts = vec!["older prompt".to_owned(), "draft two".to_owned()];
        let mut reader = rune_term::input::KeyReader::new();
        let mut selected = 0;
        let mut gestures = IdleGestures::default();
        reader.replace("draft one");
        idle_key(
            &commands,
            KeyAction::Escape,
            &mut reader,
            &mut selected,
            &[],
            &prompts,
            &mut gestures,
        );
        assert_eq!(reader.line(), "");
        let text = gestures.cleared.take().expect("escape kept the draft");
        host.save_cleared(&text);
        let recall = host.recall_list(&prompts);
        assert_eq!(recall, ["older prompt", "draft two", "draft one"]);
        idle_key(
            &commands,
            KeyAction::Up,
            &mut reader,
            &mut selected,
            &[],
            &recall,
            &mut gestures,
        );
        assert_eq!(reader.line(), "draft one");

        // A cleared draft equal to the last recorded prompt appears once.
        let host = test_host();
        host.save_cleared("draft two");
        assert_eq!(host.recall_list(&prompts), prompts);
    }

    #[test]
    fn eleven_clears_keep_ten() {
        let host = test_host();
        for index in 0..11 {
            host.save_cleared(&format!("draft {index}"));
        }
        let recall = host.recall_list(&[]);
        assert_eq!(recall.len(), 10);
        assert_eq!(recall.first().map(String::as_str), Some("draft 1"));
        assert_eq!(recall.last().map(String::as_str), Some("draft 10"));
    }

    #[test]
    fn caught_worker_panic_renders_one_diagnostic_without_duplicate_status_rows() {
        // A subprocess makes writes from the default panic hook observable,
        // rather than letting the test harness capture and hide the defect.
        if std::env::var_os("RUNE_R059_PANIC_CHILD").is_none() {
            let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "--exact",
                    "session::tests::caught_worker_panic_renders_one_diagnostic_without_duplicate_status_rows",
                    "--nocapture",
                ])
                .env("RUNE_R059_PANIC_CHILD", "1")
                .output()
                .expect("panic fixture subprocess");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{stdout}\n{stderr}");
            assert!(stderr.is_empty(), "panic bypassed the renderer: {stderr}");
            assert!(!stdout.contains("panicked at"), "{stdout}");
            assert!(
                !stdout.contains('\u{1b}'),
                "terminal writes bypassed the sink: {stdout}"
            );
            let capture = stdout
                .lines()
                // With one test thread the test's own name begins the line.
                .find_map(|line| line.split_once("R059_CAPTURE:"))
                .map(|(_, capture)| capture)
                .expect("renderer capture");
            let bytes: Vec<u8> = serde_json::from_str(capture).expect("frame bytes");
            let mut grid = rune_term::Grid::new(80, 24).expect("grid");
            grid.feed(&bytes).expect("replay");
            let screen = grid.text();
            assert_eq!(
                screen.matches("worker panicked: R059_FIXTURE").count(),
                1,
                "{screen}"
            );
            assert_eq!(screen.matches("/ commands").count(), 1, "{screen}");
            assert_eq!(screen.matches("test | ").count(), 1, "{screen}");
            assert_eq!(screen.matches("draft after panic").count(), 1, "{screen}");
            assert!(screen.contains("partial before panic"), "{screen}");
            assert!(screen.contains("next turn answer"), "{screen}");
            return;
        }

        let bytes = Arc::new(Mutex::new(Vec::new()));
        let out: LiveSink = Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes))));
        let host = test_host();
        *host.screen.live_out.lock().expect("output") = Some(Arc::clone(&out));
        let mut reader = rune_term::input::KeyReader::new();
        reader.replace("draft after panic");
        host.draw_stream_with(reader.line(), reader.column());
        let mut history = History::new();
        history.push_user("panic fixture");
        let (result, diagnostic) = run_on_worker::<turn::TurnOutcome, _, _>(
            &mut history,
            |_| {
                host.emit(Event::TextDelta {
                    delta: "partial before panic".to_owned(),
                });
                // Bounded, debug-only fixture also checks terminal sanitization.
                std::panic::panic_any(String::from("R059_FIXTURE\u{1b}[2J"));
            },
            || std::thread::sleep(std::time::Duration::from_millis(1)),
        );
        let lines = report_failed_turn(
            &result.expect_err("caught panic"),
            &host,
            diagnostic.as_deref(),
            "test",
        );
        host.clear_events();
        host.clear_streaming();
        let mut sink = LockedSink { stream: out };
        close_turn(&host, &mut sink, &mut reader, &lines, None, &[], false).expect("closed");
        // A subsequent worker and frame must still be usable, and redraws must
        // not settle the diagnostic a second time.
        let (_, diagnostic) = run_on_worker::<turn::TurnOutcome, _, _>(
            &mut history,
            |_| Err(rune_agent::steering::cancelled_error()),
            || {},
        );
        assert!(diagnostic.is_none());
        host.draw_stream_with(reader.line(), reader.column());
        close_turn(
            &host,
            &mut sink,
            &mut reader,
            &["next turn answer".to_owned()],
            None,
            &[],
            false,
        )
        .expect("next turn closed");
        println!(
            "R059_CAPTURE:{}",
            serde_json::to_string(&*bytes.lock().expect("bytes")).expect("json")
        );
    }

    #[test]
    fn a_caught_worker_panic_reports_an_internal_failure() {
        let host = test_host();
        let mut history = History::new();
        history.push_user("panic fixture");
        let (result, diagnostic) = run_on_worker::<turn::TurnOutcome, _, _>(
            &mut history,
            |_| {
                host.emit(Event::TextDelta {
                    delta: "partial before panic".to_owned(),
                });
                panic!("R060_FIXTURE");
            },
            || std::thread::sleep(std::time::Duration::from_millis(1)),
        );

        let error = result.expect_err("caught worker panic");
        assert_eq!(error.code(), ErrorCode::Internal);
        let lines = report_failed_turn(&error, &host, diagnostic.as_deref(), "test").join("\n");
        assert!(lines.contains("error: internal worker failure"), "{lines}");
        assert!(lines.contains("partial before panic"), "{lines}");
        assert_eq!(
            lines.matches("worker panicked: R060_FIXTURE").count(),
            1,
            "{lines}"
        );
        assert!(!lines.contains("interrupted"), "{lines}");
    }

    #[test]
    fn a_turn_that_panics_keeps_the_conversation_it_started_with() {
        // A panic inside a turn ends that exchange and nothing more: falling
        // back to an empty history would throw away every earlier turn.
        let mut history = History::new();
        history.push_user("first question");
        history.push_assistant(vec![rune_net::message::ContentPart::Text {
            text: "first answer".to_owned(),
        }]);
        history.push_user("second question");

        let (result, diagnostic) = run_on_worker::<turn::TurnOutcome, _, _>(
            &mut history,
            |taken| {
                // Stopped partway: an assistant turn holding a call with no
                // result, which every later request would be refused for.
                taken.push_assistant(vec![rune_net::message::ContentPart::ToolCall {
                    id: rune_core::id::ToolCallId::new("call-1").expect("id"),
                    name: "read_file".to_owned(),
                    arguments: "{}".to_owned(),
                }]);
                panic!("the turn failed");
            },
            || std::thread::sleep(std::time::Duration::from_millis(1)),
        );

        assert_eq!(
            result.err().map(|err| err.code()),
            Some(ErrorCode::Internal)
        );
        assert_eq!(
            diagnostic.as_deref(),
            Some("worker panicked: the turn failed")
        );
        assert_eq!(history.len(), 3, "the conversation was not kept");
        assert_eq!(history.turns()[0].text(), "first question");
        assert_eq!(history.turns()[2].text(), "second question");
        history
            .validate()
            .expect("the kept conversation can still be sent");
    }

    #[test]
    fn a_finished_turn_hands_back_what_it_added() {
        let mut history = History::new();
        history.push_user("question");
        let (result, diagnostic) = run_on_worker::<turn::TurnOutcome, _, _>(
            &mut history,
            |taken| {
                taken.push_assistant(vec![rune_net::message::ContentPart::Text {
                    text: "answer".to_owned(),
                }]);
                Err(rune_agent::steering::cancelled_error())
            },
            || {},
        );
        assert_eq!(
            result.expect_err("cancelled turn").code(),
            ErrorCode::Cancelled
        );
        assert!(diagnostic.is_none());
        assert_eq!(history.len(), 2);
        assert_eq!(history.turns()[1].text(), "answer");
    }

    #[test]
    fn a_cancelled_turn_keeps_what_streamed_and_says_it_was_interrupted() {
        // The reader watched the partial answer arrive, so a transcript that
        // dropped it would disagree with the screen they just saw.
        let host = test_host();
        if let Ok(mut streaming) = host.stream.text.lock() {
            streaming.answer.push_str("half an answer");
        }
        let lines = report_failed_turn(
            &rune_agent::steering::cancelled_error(),
            &host,
            None,
            "test",
        )
        .join("\n");
        assert!(lines.contains("half an answer"), "{lines}");
        assert!(lines.contains("[interrupted]"), "{lines}");
        assert!(
            !lines.contains("failed"),
            "a cancel is not a failure: {lines}"
        );
    }

    #[test]
    fn cancelled_answers_keep_only_text_not_already_in_the_conversation() {
        let mut history = History::new();
        history.push_user("an earlier question");
        history.push_assistant(vec![rune_net::message::ContentPart::Text {
            text: "an earlier answer".to_owned(),
        }]);
        history.push_user("slow");
        let start = history.len();
        history.push_assistant(vec![rune_net::message::ContentPart::Text {
            text: "STREAM-01\n".to_owned(),
        }]);
        retain_partial_answer(&mut history, start, "STREAM-01\nSTREAM-02\nSTREAM-03\n");
        assert_eq!(history.turns()[3].text(), "STREAM-01\n");
        assert_eq!(history.turns()[4].text(), "STREAM-02\nSTREAM-03\n");

        // Cancelling after text is in history, or before any arrives, adds none.
        retain_partial_answer(&mut history, start, "STREAM-01\nSTREAM-02\nSTREAM-03\n");
        retain_partial_answer(&mut history, start, "");
        assert_eq!(history.len(), 5);
        history
            .validate()
            .expect("the next request can use the partial answer");
    }

    #[test]
    fn a_failed_turn_names_the_failure_and_what_to_do() {
        let host = test_host();
        let err = RuneError::new(
            ErrorCode::TransportFailure,
            "the endpoint closed the stream",
        )
        .with_hint("check the provider status");
        let lines = report_failed_turn(&err, &host, None, "test").join("\n");
        assert!(lines.contains("the endpoint closed the stream"), "{lines}");
        assert!(lines.contains("check the provider status"), "{lines}");
    }

    #[test]
    fn the_status_line_is_drawn_above_the_input() {
        // Where a reader looks for it, and where it does not move as an answer
        // arrives.
        let host = test_host();
        let bytes = host
            .paint(&[], None, &["> ".to_owned()], &[], (0, 2))
            .expect("painted");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let status = text.find("auto").expect("the status line");
        let input = text.find("> ").expect("the input row");
        assert!(
            status < input,
            "the status line was drawn below the input: {text:?}"
        );
    }

    fn plan_of(statuses: &[rune_tools::update_plan::Status]) -> rune_tools::PlanUpdate {
        rune_tools::PlanUpdate {
            version: 1,
            explanation: None,
            plan: statuses
                .iter()
                .enumerate()
                .map(|(index, status)| rune_tools::update_plan::Step {
                    step: format!("step {}", index.saturating_add(1)),
                    status: *status,
                })
                .collect(),
        }
    }

    #[test]
    fn plan_rows_show_at_most_five() {
        use rune_tools::update_plan::Status::{Completed, InProgress, Pending};
        let five = plan_of(&[Completed, InProgress, Pending, Pending, Pending]);
        assert_eq!(
            plain_rows(&pinned_plan_rows(&five, 80, "", "", false)),
            [
                "[x] step 1",
                "[~] step 2",
                "[ ] step 3",
                "[ ] step 4",
                "[ ] step 5"
            ]
        );
        let seven = plan_of(&[
            Completed, Completed, Completed, InProgress, Pending, Pending, Pending,
        ]);
        assert_eq!(
            plain_rows(&pinned_plan_rows(&seven, 80, "", "", false)),
            [
                "[x] step 3",
                "[~] step 4",
                "[ ] step 5",
                "[ ] step 6",
                "3/7 done, 3 more"
            ]
        );
        let near_end = plan_of(&[
            Completed, Completed, Completed, Completed, Completed, Pending,
        ]);
        assert_eq!(
            plain_rows(&pinned_plan_rows(&near_end, 80, "", "", false)),
            [
                "[x] step 3",
                "[x] step 4",
                "[x] step 5",
                "[ ] step 6",
                "5/6 done, 2 more"
            ]
        );
        let mut long = plan_of(&[InProgress]);
        long.plan[0].step = "a".repeat(40);
        let rows = plain_rows(&pinned_plan_rows(&long, 20, "", "", false));
        assert_eq!(rows.len(), 1);
        assert!(rows[0].ends_with('\u{2026}'), "{rows:?}");
        assert!(rune_term::width::str_width(&rows[0]) <= 20, "{rows:?}");
    }

    #[test]
    fn plan_rows_hide_a_finished_plan() {
        use rune_tools::update_plan::Status::Completed;
        let done = plan_of(&[Completed, Completed]);
        assert!(pinned_plan_rows(&done, 80, "", "", false).is_empty());
        assert!(pinned_plan_rows(&plan_of(&[]), 80, "", "", false).is_empty());
    }

    #[test]
    fn plan_rows_sit_above_the_lanes_and_toggle() {
        use rune_tools::update_plan::Status::{InProgress, Pending};
        let host = test_host();
        host.emit(Event::PlanUpdated {
            update: plan_of(&[InProgress, Pending]),
        });
        assert_eq!(
            plain_rows(&host.pinned_plan(80)),
            ["[~] step 1", "[ ] step 2"]
        );
        lock_value(&host.queued).push_back("later".to_owned().into());
        let rows = plain_rows(&host.status_rows(None));
        let plan = rows
            .iter()
            .position(|row| row == "[~] step 1")
            .expect("plan row");
        let lane = rows
            .iter()
            .position(|row| row.starts_with("queued 1"))
            .expect("lane row");
        assert!(plan < lane, "{rows:?}");
        host.toggle_plan();
        assert!(host.pinned_plan(80).is_empty());
        host.toggle_plan();
        assert_eq!(host.pinned_plan(80).len(), 2);
    }

    #[test]
    fn stopping_a_task_from_the_picker_answers_an_ask() {
        let mut host = test_host();
        host.registry
            .insert(Box::new(rune_tools::shell::Shell::new(
                &BudgetSet::default(),
            )))
            .expect("registered");
        *host.mode.get_mut().expect("mode") = PermissionMode::Ask;
        host.stop_task("no-such-session");
        let events = host.events.lock().expect("events");
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::ToolDenied { .. })),
            "{events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::ToolFinished { .. })),
            "{events:?}"
        );
    }

    #[test]
    fn task_rows_name_the_id_age_command_and_last_line() {
        let task = rune_tools::BackgroundTask {
            id: "s1".to_owned(),
            command: "sleep 30".to_owned(),
            started: std::time::Instant::now(),
            last_line: "waiting".to_owned(),
        };
        assert_eq!(
            task_rows(std::slice::from_ref(&task), 80, false),
            ["s1  0s  sleep 30  waiting"]
        );
        let long = rune_tools::BackgroundTask {
            command: "x".repeat(60),
            last_line: "y".repeat(60),
            ..task
        };
        let row = &task_rows(&[long], 70, false)[0];
        assert!(rune_term::width::str_width(row) <= 70, "{row}");
        assert!(
            row.contains(&format!("{}\u{2026}", "x".repeat(39))),
            "{row}"
        );
        assert_eq!(task_age(std::time::Duration::from_secs(65)), "1m05s");
        assert_eq!(task_age(std::time::Duration::from_secs(3725)), "1h02m");
    }

    /// Input that has ended, counting how often it is asked.
    struct EndedInput(usize);

    impl InputSource for EndedInput {
        fn next_line(&mut self) -> Result<Option<String>> {
            Ok(None)
        }

        fn poll_line(&mut self, _timeout: std::time::Duration) -> Result<rune_term::shell::Polled> {
            self.0 = self.0.saturating_add(1);
            Ok(rune_term::shell::Polled::End)
        }
    }

    #[test]
    fn a_turn_without_input_does_not_keep_asking_for_it() {
        let host = test_host();
        let mut input = EndedInput(0);
        let started = std::time::Instant::now();
        let steered = run_accessible(&mut History::new(), &host, &mut input, |_| {
            std::thread::sleep(std::time::Duration::from_millis(200));
            Ok(())
        });
        steered.outcome.expect("the work ended");
        let most = started
            .elapsed()
            .as_millis()
            .checked_div(rune_term::shell::POLL_INTERVAL.as_millis())
            .and_then(|polls| usize::try_from(polls).ok())
            .expect("a count");
        assert!(input.0 <= most.saturating_add(1), "{} of {most}", input.0);
    }

    #[test]
    fn lane_rows_cap_at_three_with_a_remainder() {
        let host = test_host();
        assert!(host.lane_rows(100).is_empty());
        lock_value(&host.pending_steer).push("a".to_owned());
        lock_value(&host.queued).extend(["b", "c", "d"].map(|text| text.to_owned().into()));
        assert_eq!(
            plain_rows(&host.lane_rows(100)),
            ["steering: a", "queued 1: b", "queued 2: c", "and 1 more"]
        );
    }

    #[test]
    fn lane_rows_cut_at_sixty_characters() {
        let mut host = test_host();
        lock_value(&host.queued).extend(["x".repeat(70), "one\ntwo".to_owned()].map(Into::into));
        let long = format!("queued 1: {}\u{2026}", "x".repeat(60));
        assert_eq!(
            plain_rows(&host.lane_rows(100)),
            [long, "queued 2: one two".to_owned()]
        );
        host.ascii = true;
        let rows = plain_rows(&host.lane_rows(100));
        assert_eq!(rows[0], format!("queued 1: {}...", "x".repeat(60)));
        assert_eq!(
            plain_rows(&host.lane_rows(12)),
            ["queued 1: xx", "queued 2: on"]
        );
    }

    #[test]
    fn the_running_hints_offer_alt_up_only_while_something_waits() {
        let host = test_host();
        let hints = transcript::sanitize(&host.status_line_in(200, Some(UiState::Running)));
        assert!(hints.contains("enter steer   tab queue"), "{hints}");
        assert!(!hints.contains("alt-up edit queued"), "{hints}");
        lock_value(&host.queued).push_back("later".to_owned().into());
        let hints = transcript::sanitize(&host.status_line_in(200, Some(UiState::Running)));
        assert!(hints.contains("tab queue   alt-up edit queued"), "{hints}");
        assert!(hints.contains("queued 1"), "{hints}");
    }

    #[test]
    fn an_interrupted_turn_returns_steering_and_the_queue_to_the_draft() {
        let host = test_host();
        lock_value(&host.queued).extend(["x", "y"].map(|text| text.to_owned().into()));
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let mut sink = LockedSink {
            stream: Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes)))),
        };
        let mut reader = rune_term::input::KeyReader::line_mode();
        reader.replace("typing");
        close_turn(
            &host,
            &mut sink,
            &mut reader,
            &[],
            None,
            &["steer".to_owned()],
            true,
        )
        .expect("closed");
        assert_eq!(reader.line(), "steer\n\nx\n\ny\n\ntyping");
        assert!(lock_value(&host.queued).is_empty());
        let shown = String::from_utf8_lossy(&bytes.lock().expect("bytes")).into_owned();
        assert!(
            shown.contains("3 unsent message(s) returned to the draft"),
            "{shown:?}"
        );
    }

    #[test]
    fn a_queued_image_is_attached_again_when_its_message_returns_to_the_draft() {
        let host = test_host();
        let mut reader = rune_term::input::KeyReader::line_mode();
        let queue = |reader: &mut rune_term::input::KeyReader, name: &str| {
            reader.type_ahead("look at");
            reader.attach_image(name.into(), 2048);
            reader.type_ahead(" closely");
            let message = Queued::of(reader, lane_text(reader));
            assert_eq!(message.text, "look at [image #1] closely");
            assert_eq!(message.files(), [std::path::PathBuf::from(name)]);
            lock_value(&host.queued).push_back(message);
            reader.clear();
        };
        queue(&mut reader, "one.png");
        queue(&mut reader, "two.png");
        reader.type_ahead("typing");
        let mut sink = LockedSink {
            stream: Arc::new(Mutex::new(SharedSink(Arc::default()))),
        };
        close_turn(&host, &mut sink, &mut reader, &[], None, &[], true).expect("closed");
        assert_eq!(
            reader.expanded_line(),
            "look at [image #1] closely\n\nlook at [image #2] closely\n\ntyping"
        );
        let files: Vec<_> = reader.images().into_iter().map(|image| image.0).collect();
        assert_eq!(files, ["one.png", "two.png"].map(std::path::PathBuf::from));
    }

    #[test]
    fn a_finished_turn_keeps_the_queue_and_restores_steering_with_blank_lines() {
        let host = test_host();
        lock_value(&host.queued).push_back("next".to_owned().into());
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let mut sink = LockedSink {
            stream: Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes)))),
        };
        let mut reader = rune_term::input::KeyReader::line_mode();
        close_turn(
            &host,
            &mut sink,
            &mut reader,
            &[],
            None,
            &["one".to_owned(), "two".to_owned()],
            false,
        )
        .expect("closed");
        assert_eq!(reader.line(), "one\n\ntwo");
        assert_eq!(lock_value(&host.queued).len(), 1);
    }

    #[test]
    fn a_finished_turn_is_printed_once_above_the_live_region() {
        // Finished lines join the terminal's own scrollback, so they are
        // written in the flow rather than positioned. Everything after them is
        // the region that gets redrawn in place.
        let host = test_host();
        let lines = vec!["a line".to_owned()];
        let bytes = host
            .paint(&lines, None, &[], &[], (0, 0))
            .expect("painted the first screen");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(
            text.contains("a line\r\n"),
            "the finished line was not printed in the flow: {text:?}"
        );
    }

    #[test]
    fn the_live_region_carries_the_status_line() {
        let host = test_host();
        let bytes = host.paint(&[], None, &[], &[], (0, 0)).expect("painted");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(
            text.contains("test"),
            "the status line was not drawn: {text:?}"
        );
        assert!(text.contains("auto"), "{text:?}");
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

    /// A reviewer that answers with whatever it was given. A clear names the
    /// action it was sent, as a real one does.
    struct Scripted(ReviewOutcome);

    impl Reviewer for Scripted {
        fn review(&self, request: &ReviewRequest) -> ReviewOutcome {
            match &self.0 {
                ReviewOutcome::Clear { .. } => ReviewOutcome::Clear {
                    reviewed_action: request.action.clone(),
                },
                other => other.clone(),
            }
        }
    }

    /// Builds a host in automatic mode with the given reviewer.
    fn host_with_reviewer(outcome: ReviewOutcome) -> SessionHost {
        let mut host = test_host();
        *host.mode.get_mut().expect("mode") = PermissionMode::Auto;
        host.review = AutoReview::new(Some(Box::new(Scripted(outcome))), &BudgetSet::new());
        host
    }

    #[test]
    fn an_unresolved_action_is_cleared_by_review_in_automatic_mode() {
        // Automatic mode reviews instead of prompting, so an action the rules
        // do not decide is allowed when the reviewer clears it.
        let host = host_with_reviewer(ReviewOutcome::Clear {
            reviewed_action: String::new(),
        });
        let (outcome, reason) = host.decide("shell", Some("touch /tmp/x"));
        assert_eq!(outcome, Outcome::Allow, "{reason}");
        assert!(reason.contains("cleared by review"), "{reason}");
    }

    #[test]
    fn a_cautioning_review_without_a_person_holds_the_action_with_its_reason() {
        let host = host_with_reviewer(ReviewOutcome::Caution {
            reason: "it writes outside the project".to_owned(),
        });
        let (outcome, reason) = host.decide("shell", Some("touch /tmp/x"));
        assert_eq!(outcome, Outcome::Deny, "{reason}");
        assert_eq!(
            reason,
            "held by the safety reviewer: it writes outside the project"
        );
    }

    /// Answers every approval `host` raises with `outcome`, and returns what
    /// was asked once the host lets go of the channel.
    fn answering(
        host: &SessionHost,
        outcome: ApprovalOutcome,
    ) -> std::thread::JoinHandle<Vec<String>> {
        let (sender, requests) = mpsc::channel::<ApprovalRequest>();
        *host.approval_requests.lock().expect("slot") = Some(sender);
        std::thread::spawn(move || {
            requests
                .iter()
                .map(|request| {
                    let shown = approval_lines(&request, usize::MAX).join("\n");
                    let _ = request.answer.send(outcome.into());
                    shown
                })
                .collect()
        })
    }

    #[test]
    fn a_held_action_is_put_to_the_user_with_the_reviewers_reason() {
        for (answer, expected) in [
            (ApprovalOutcome::RunOnce, Outcome::Allow),
            (ApprovalOutcome::Deny, Outcome::Deny),
        ] {
            let host = host_with_reviewer(ReviewOutcome::Caution {
                reason: "it writes outside the project".to_owned(),
            });
            let user = answering(&host, answer);
            let (outcome, reason) = host.decide("shell", Some("touch /tmp/x"));
            *host.approval_requests.lock().expect("slot") = None;
            let asked = user.join().expect("answered");
            assert_eq!(outcome, expected, "{reason}");
            assert_eq!(asked.len(), 1);
            assert!(
                asked[0]
                    .contains("why: held by the safety reviewer: it writes outside the project"),
                "{asked:?}"
            );
        }
    }

    #[test]
    fn a_command_that_destroys_or_publishes_is_put_to_the_user_whatever_a_review_says() {
        let host = host_with_reviewer(ReviewOutcome::Clear {
            reviewed_action: String::new(),
        });
        let user = answering(&host, ApprovalOutcome::Deny);
        for line in ["python gen.py && rm a.txt", "git push", "sudo ls"] {
            assert_eq!(host.decide("shell", Some(line)).0, Outcome::Deny, "{line}");
        }
        *host.approval_requests.lock().expect("slot") = None;
        let asked = user.join().expect("answered");
        assert_eq!(asked.len(), 3, "each was asked about");
        assert!(
            asked[0].contains("why: `rm a.txt` needs a person's approval"),
            "{asked:?}"
        );
    }

    #[test]
    fn a_reviewer_is_told_the_prompt_and_the_corrections_the_turn_took_in() {
        type Told = (Vec<String>, Vec<String>);
        /// Holds every action and keeps what the user is said to have written, in
        /// earlier turns and in this one.
        struct Recording(Arc<Mutex<Vec<Told>>>);
        impl Reviewer for Recording {
            fn review(&self, request: &ReviewRequest) -> ReviewOutcome {
                let heads = |messages: &[rune_policy::review::Shown]| {
                    messages.iter().map(|text| text.head.clone()).collect()
                };
                self.0.lock().expect("lock").push((
                    heads(&request.earlier_messages),
                    heads(&request.user_messages),
                ));
                ReviewOutcome::Invalid
            }
        }
        let seen = Arc::default();
        let mut host = test_host();
        host.review = AutoReview::new(
            Some(Box::new(Recording(Arc::clone(&seen)))),
            &BudgetSet::new(),
        );
        host.review.begin_turn("first");
        host.decide("shell", Some("touch a"));
        for text in ["taken in", "still waiting"] {
            host.pending_steer
                .lock()
                .expect("lock")
                .push(text.to_owned());
        }
        host.emit(Event::SteeringApplied {
            count: 1,
            boundary: rune_agent::Boundary::Finalizing,
            text: String::new(),
        });
        host.decide("shell", Some("touch b"));
        host.review.begin_turn("second");
        host.decide("shell", Some("touch c"));
        // What was written in one conversation says nothing about the next.
        let home = tempfile::tempdir().expect("home");
        let root = Utf8PathBuf::from_path_buf(home.path().to_owned()).expect("UTF-8");
        let paths = Paths::resolve(Some(root.as_str()), None, None, None, None);
        host.follow_session(&paths, &SessionId::generate(), true);
        host.review.begin_turn("third");
        host.decide("shell", Some("touch d"));
        let told = |earlier: &[&str], now: &[&str]| -> Told {
            let owned = |texts: &[&str]| texts.iter().map(|text| (*text).to_owned()).collect();
            (owned(earlier), owned(now))
        };
        assert_eq!(
            *seen.lock().expect("lock"),
            [
                told(&[], &["first"]),
                told(&[], &["first", "taken in"]),
                told(&["first", "taken in"], &["second"]),
                told(&[], &["third"]),
            ]
        );
    }

    #[test]
    fn an_answer_for_the_session_is_not_reviewed_again() {
        let host = host_with_reviewer(ReviewOutcome::Caution {
            reason: "held".to_owned(),
        });
        let user = answering(&host, ApprovalOutcome::RememberForSession);
        for _ in 0..2 {
            let (outcome, reason) = host.decide("shell", Some("touch /tmp/x"));
            assert_eq!(outcome, Outcome::Allow, "{reason}");
        }
        *host.approval_requests.lock().expect("slot") = None;
        assert_eq!(user.join().expect("answered").len(), 1);
    }

    #[test]
    fn a_failed_review_asks_the_user_with_a_notice() {
        // An unavailable reviewer is not a judgment about the action, so it
        // neither holds nor approves it: the user is asked, and told why.
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let out: LiveSink = Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes))));
        let host = host_with_reviewer(ReviewOutcome::Unavailable {
            reason: "the reviewer could not be reached".to_owned(),
        });
        *host.screen.live_out.lock().expect("lock") = Some(out);
        let (answers, requests) = mpsc::channel::<ApprovalRequest>();
        *host.approval_requests.lock().expect("approvals") = Some(answers);
        let user = std::thread::spawn(move || {
            let request = requests.recv().expect("an approval prompt");
            assert_eq!(request.target, "touch /tmp/x");
            request
                .answer
                .send(ApprovalOutcome::RunOnce.into())
                .expect("answered");
        });

        let (outcome, reason) = host.decide("shell", Some("touch /tmp/x"));
        user.join().expect("the prompt was answered");
        assert_eq!(outcome, Outcome::Allow, "{reason}");
        assert!(reason.contains("approved for this call"), "{reason}");

        let mut grid = rune_term::Grid::new(80, 24).expect("grid");
        grid.feed(&bytes.lock().expect("bytes")).expect("feed");
        // The notice wraps at the terminal width, so it is read row by row.
        let text = grid.text();
        for part in [
            "the safety reviewer could not answer (the reviewer could not be reached);",
            "asking you instead",
        ] {
            assert!(text.contains(part), "{text}");
        }
    }

    #[test]
    fn a_failed_review_without_a_person_stays_unresolved() {
        // Nobody to ask leaves the action as unresolved as it was, not denied
        // and not approved.
        let host = host_with_reviewer(ReviewOutcome::Unavailable {
            reason: "the reviewer could not be reached".to_owned(),
        });
        let (outcome, reason) = host.decide("shell", Some("touch /tmp/x"));
        assert_eq!(outcome, Outcome::Ask, "{reason}");
    }

    #[test]
    fn an_allowlisted_action_never_reaches_the_reviewer() {
        // A rule that already decided must not cost a review, or the budget
        // would be spent on the commands that were never in question.
        let host = host_with_reviewer(ReviewOutcome::Caution {
            reason: "should not be consulted".to_owned(),
        });
        let (outcome, reason) = host.decide("read_file", Some("src/main.rs"));
        assert_eq!(outcome, Outcome::Allow, "{reason}");
        assert!(!reason.contains("should not be consulted"), "{reason}");
    }

    #[test]
    fn a_reviewer_is_only_consulted_in_automatic_mode() {
        let mut host = host_with_reviewer(ReviewOutcome::Caution {
            reason: "should not be consulted".to_owned(),
        });
        *host.mode.get_mut().expect("mode") = PermissionMode::FullAccess;
        let (outcome, _) = host.decide("shell", Some("touch /tmp/x"));
        assert_eq!(outcome, Outcome::Allow);
    }

    #[test]
    fn an_unresolved_action_is_never_approved_without_a_decision() {
        // Nothing judged it: no rule allowed it and no reviewer saw it. Whether
        // a person is watching is not a decision, so it stays unresolved.
        let mut host = test_host();
        *host.mode.get_mut().expect("mode") = PermissionMode::Auto;
        let (outcome, reason) = host.decide("shell", Some("touch /tmp/x"));
        assert_eq!(outcome, Outcome::Ask, "{reason}");
    }

    #[test]
    fn private_network_access_requires_a_user_answer_in_every_mode() {
        for mode in [
            PermissionMode::Ask,
            PermissionMode::Auto,
            PermissionMode::FullAccess,
        ] {
            let mut host = host_with_reviewer(ReviewOutcome::Clear {
                reviewed_action: "domain:localhost".to_owned(),
            });
            *host.mode.get_mut().expect("mode") = mode;
            host.rules
                .get_mut()
                .expect("rules")
                .push(rune_policy::rules::Rule::allow(
                    "web_fetch",
                    "*",
                    rune_policy::decision::Layer::User,
                ));
            host.rules
                .get_mut()
                .expect("rules")
                .push(rune_policy::rules::Rule::allow(
                    "*",
                    "*",
                    rune_policy::decision::Layer::User,
                ));
            assert_eq!(
                host.decide("web_fetch", Some("domain:localhost")).0,
                Outcome::Allow
            );
            assert_eq!(
                host.decide_private_network(Some("domain:localhost")).0,
                Outcome::Ask
            );
            let (requests, pending) = mpsc::channel();
            *host.approval_requests.lock().expect("lock") = Some(requests);
            std::thread::scope(|scope| {
                let worker = scope.spawn(|| {
                    let first = host.decide_private_network(Some("domain:localhost"));
                    let second = host.decide_private_network(Some("domain:localhost"));
                    (first, second)
                });
                let request = pending
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .expect("separate private-network approval");
                assert_eq!(request.tool, "web_fetch_private");
                assert_eq!(request.target, "domain:localhost");
                assert!(request.reason.contains("private-network access"));
                assert!(request.reason.contains("redirects"));
                request
                    .answer
                    .send(ApprovalOutcome::RunOnce.into())
                    .expect("approve once");
                let request = pending
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .expect("approval cannot leak to the next call");
                request
                    .answer
                    .send(ApprovalOutcome::Deny.into())
                    .expect("deny");
                let (first, second) = worker.join().expect("worker");
                assert_eq!(first.0, Outcome::Allow);
                assert_eq!(second.0, Outcome::Deny);
            });
        }
    }

    #[test]
    fn leaving_the_sandbox_is_asked_every_time_in_every_mode() {
        for mode in [
            PermissionMode::Ask,
            PermissionMode::Auto,
            PermissionMode::FullAccess,
        ] {
            let mut host = host_with_reviewer(ReviewOutcome::Clear {
                reviewed_action: "touch x".to_owned(),
            });
            *host.mode.get_mut().expect("mode") = mode;
            for tool in ["*", "shell", rune_tools::shell::OUTSIDE_SANDBOX] {
                host.rules
                    .get_mut()
                    .expect("rules")
                    .push(rune_policy::rules::Rule::allow(
                        tool,
                        "*",
                        rune_policy::decision::Layer::User,
                    ));
            }
            let arguments = serde_json::json!({ "cwd": "sub" });
            let ask = || host.decide_outside_sandbox(Some("touch x"), &arguments);
            // Nobody to ask leaves it open, which the loop does not run.
            assert_eq!(ask().0, Outcome::Ask, "{mode}");
            let (requests, pending) = mpsc::channel();
            *host.approval_requests.lock().expect("lock") = Some(requests);
            std::thread::scope(|scope| {
                let worker = scope.spawn(|| (ask(), ask()));
                for answer in [ApprovalOutcome::RunOnce, ApprovalOutcome::Deny] {
                    let request = pending
                        .recv_timeout(std::time::Duration::from_secs(20))
                        .expect("a question for each command");
                    assert!(!request.rememberable && request.project_pattern.is_none());
                    let shown = approval_lines(&request, 200).join("\n");
                    for part in [
                        "run this command outside the sandbox?",
                        "shell wants to run:",
                        "touch x",
                        "in sub",
                        "delete any file of yours",
                    ] {
                        assert!(shown.contains(part), "{shown}");
                    }
                    request.answer.send(answer.into()).expect("answer");
                }
                let (first, second) = worker.join().expect("worker");
                assert_eq!(first.0, Outcome::Allow);
                assert_eq!(second.0, Outcome::Deny);
            });
        }
    }

    #[test]
    fn a_refused_host_is_the_users_question_in_every_mode() {
        use rune_tools::hosts::HostAnswer;
        for mode in [PermissionMode::Auto, PermissionMode::FullAccess] {
            let mut host = host_with_reviewer(ReviewOutcome::Clear {
                reviewed_action: "a.test:443".to_owned(),
            });
            *host.mode.get_mut().expect("mode") = mode;
            host.permission_settings.project_network_hosts = vec!["a.test".to_owned()];
            // Nobody to ask is no answer, so a later question is still put.
            assert_eq!(host.ask_about_host("a.test:443"), HostAnswer::Unanswered);
            let (requests, pending) = mpsc::channel();
            *host.approval_requests.lock().expect("lock") = Some(requests);
            for (answer, expected) in [
                (ApprovalOutcome::Deny, HostAnswer::No),
                (ApprovalOutcome::RunOnce, HostAnswer::Once),
                (ApprovalOutcome::RememberForSession, HostAnswer::Session),
            ] {
                std::thread::scope(|scope| {
                    let worker = scope.spawn(|| host.ask_about_host("a.test:443"));
                    let request = pending
                        .recv_timeout(std::time::Duration::from_secs(20))
                        .expect("a question");
                    // Once or for the session: no rule is offered.
                    assert!(request.rememberable && request.project_pattern.is_none());
                    let shown = approval_lines(&request, 300).join("\n");
                    for part in [
                        "let the command reach this host?",
                        "a.test:443",
                        "which this project's .rune.toml names",
                        "it runs again if you allow it",
                    ] {
                        assert!(shown.contains(part), "{shown}");
                    }
                    request.answer.send(answer.into()).expect("answer");
                    assert_eq!(worker.join().expect("worker"), expected, "{mode}");
                });
            }
        }
        let host = test_host();
        assert_eq!(
            crate::sandbox::project_asks_for(&host.permission_settings, "a.test:443"),
            ""
        );
    }

    #[test]
    fn only_an_explicit_user_private_network_rule_can_grant_access() {
        use rune_policy::decision::Layer;
        use rune_policy::rules::Rule;
        for layer in [
            Layer::Default,
            Layer::Project,
            Layer::User,
            Layer::Session,
            Layer::Grant,
        ] {
            let mut host = test_host();
            *host.mode.get_mut().expect("mode") = PermissionMode::FullAccess;
            host.rules.get_mut().expect("rules").push(Rule::allow(
                "web_fetch_private",
                "domain:localhost",
                layer,
            ));
            let outcome = host.decide_private_network(Some("domain:localhost")).0;
            assert_eq!(
                outcome,
                if layer >= Layer::User {
                    Outcome::Allow
                } else {
                    Outcome::Ask
                }
            );
            assert_eq!(
                host.decide_private_network(Some("domain:other")).0,
                Outcome::Ask
            );
        }
        let mut host = test_host();
        *host.mode.get_mut().expect("mode") = PermissionMode::FullAccess;
        host.rules.get_mut().expect("rules").push(Rule::deny(
            "web_fetch_private",
            "*",
            Layer::User,
        ));
        let (requests, pending) = mpsc::channel();
        *host.approval_requests.lock().expect("lock") = Some(requests);
        assert_eq!(
            host.decide_private_network(Some("domain:localhost")).0,
            Outcome::Deny
        );
        assert!(
            pending.try_recv().is_err(),
            "denial cannot be overridden by a prompt"
        );
    }

    #[test]
    fn a_terminal_answer_resolves_only_the_displayed_call() {
        let mut host = test_host();
        host.rules
            .get_mut()
            .expect("rules")
            .push(rune_policy::rules::Rule::ask(
                "edit_file",
                "*",
                rune_policy::decision::Layer::Session,
            ));
        let (requests, pending) = mpsc::channel();
        *host.approval_requests.lock().expect("lock") = Some(requests);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let first = host.decide("shell", Some("touch AUDIT_SHELL_OK"));
                let second = host.decide("shell", Some("touch AUDIT_SHELL_OK"));
                (first, second)
            });
            let first = pending
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("first approval request");
            assert_eq!(first.tool, "shell");
            assert_eq!(first.target, "touch AUDIT_SHELL_OK");
            assert!(
                approval_lines(&first, 80)
                    .join("\n")
                    .contains(&first.target)
            );
            first
                .answer
                .send(ApprovalOutcome::RunOnce.into())
                .expect("approve once");
            let second = pending
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("the same command needs another approval");
            second
                .answer
                .send(ApprovalOutcome::Deny.into())
                .expect("deny");
            let (first, second) = worker.join().expect("worker");
            assert_eq!(first.0, Outcome::Allow, "{}", first.1);
            assert_eq!(second.0, Outcome::Deny, "{}", second.1);
        });
    }

    #[test]
    fn interrupt_reaches_the_tool_context() {
        let host = test_host();
        let context = Host::context(&host);
        assert!(!context.is_cancelled());
        host.interrupt();
        assert!(host.cancellation.is_cancelled());
        assert!(
            context.is_cancelled(),
            "the running tool sees the interrupt"
        );
        host.cancellation.reset();
        host.fresh_turn_context();
        assert!(
            !Host::context(&host).is_cancelled(),
            "the next turn starts with a flag of its own"
        );
        assert!(context.is_cancelled());
    }

    #[test]
    fn cancellation_wakes_a_worker_waiting_for_approval() {
        let mut host = test_host();
        host.rules
            .get_mut()
            .expect("rules")
            .push(rune_policy::rules::Rule::ask(
                "edit_file",
                "*",
                rune_policy::decision::Layer::Session,
            ));
        let (requests, pending) = mpsc::channel();
        *host.approval_requests.lock().expect("lock") = Some(requests);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| host.decide("shell", Some("touch AUDIT_SHELL_OK")));
            let request = pending
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("approval request");
            host.cancellation.cancel();
            let (answer, reason) = worker.join().expect("worker");
            assert_eq!(answer, Outcome::Deny);
            assert!(reason.contains("cancelled"), "{reason}");
            // An answer given after the cancel reaches nothing: each request
            // has its own reply channel, so it can never approve a later call.
            assert!(
                request
                    .answer
                    .send(ApprovalOutcome::RememberForSession.into())
                    .is_err()
            );
            assert!(
                !host
                    .grants
                    .lock()
                    .expect("grants")
                    .allows("shell", "touch AUDIT_SHELL_OK")
            );
        });
    }

    #[test]
    fn closed_approval_input_never_allows_a_call() {
        let mut host = test_host();
        host.rules
            .get_mut()
            .expect("rules")
            .push(rune_policy::rules::Rule::ask(
                "edit_file",
                "*",
                rune_policy::decision::Layer::Session,
            ));
        let (requests, pending) = mpsc::channel();
        *host.approval_requests.lock().expect("lock") = Some(requests);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| host.decide("shell", Some("touch AUDIT_SHELL_OK")));
            let request = pending
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("approval request");
            drop(request);
            let (answer, reason) = worker.join().expect("worker");
            assert_eq!(answer, Outcome::Deny);
            assert!(reason.contains("closed"), "{reason}");
        });
        drop(pending);
        assert_eq!(
            host.decide("shell", Some("touch AUDIT_SHELL_OK")).0,
            Outcome::Deny
        );
    }

    #[test]
    fn terminal_approval_does_not_override_a_rule_or_approve_without_input() {
        let mut host = test_host();
        host.rules
            .get_mut()
            .expect("rules")
            .push(rune_policy::rules::Rule::ask(
                "edit_file",
                "*",
                rune_policy::decision::Layer::Session,
            ));
        host.rules
            .get_mut()
            .expect("rules")
            .push(rune_policy::rules::Rule::deny(
                "read_file",
                ".env",
                rune_policy::decision::Layer::User,
            ));
        assert_eq!(
            host.decide("shell", Some("touch AUDIT_SHELL_OK")).0,
            Outcome::Ask
        );
        let (requests, pending) = mpsc::channel();
        *host.approval_requests.lock().expect("lock") = Some(requests);
        assert_eq!(
            host.decide("read_file", Some("src/main.rs")).0,
            Outcome::Allow
        );
        assert_eq!(host.decide("read_file", Some(".env")).0, Outcome::Deny);
        assert!(
            pending.try_recv().is_err(),
            "settled rules must never prompt"
        );
    }

    fn project_rule_host(config: &Utf8Path) -> SessionHost {
        let mut host = test_host();
        host.permission_settings.user_config_path = Some(config.to_owned());
        host.permission_settings.workspace = Some(Utf8PathBuf::from("/work/app"));
        host
    }

    #[test]
    fn saving_a_project_rule_appends_to_the_user_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
        let config = root.join("config.toml");
        let before = "# my settings\ntheme = \"dark\" # keep this\n\n[limits]\n";
        rune_core::paths::write_private(&config, before).expect("config");
        let host = project_rule_host(&config);
        assert_eq!(host.decide("shell", Some("docker ps")).0, Outcome::Ask);

        let shown = host
            .save_project_rule("shell", "docker ps -a")
            .expect("saved");
        assert_eq!(shown, "allow shell \"docker ps *\" in /work/app");
        let after = std::fs::read_to_string(&config).expect("read");
        let (kept, appended) = after.split_at(before.len());
        assert_eq!(kept, before);
        let today = today();
        assert_eq!(
            appended,
            format!(
                "\n[[permission.rules]]\ntool = \"shell\"\nmatch = \"docker ps *\"\n\
                 decision = \"allow\"\nworkspace = \"/work/app\"\nsaved = \"{today}\"\n"
            )
        );
        let parsed: rune_core::config::UserConfig = toml::from_str(&after).expect("parse");
        let rules = parsed.permission.expect("table").rules;
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].saved.as_deref(), Some(today.as_str()));
        // The next identical call is decided by the rule, without a prompt.
        let (outcome, _) = host.decide("shell", Some("docker ps"));
        assert_eq!(outcome, Outcome::Allow);

        // A user file that does not exist yet is created, private.
        let fresh = root.join("fresh.toml");
        let host = project_rule_host(&fresh);
        host.save_project_rule("shell", "cargo fmt --check")
            .expect("saved");
        let text = std::fs::read_to_string(&fresh).expect("created");
        assert!(text.contains("match = \"cargo fmt *\""), "{text}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&fresh)
                .expect("meta")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    fn shell_request(target: &str) -> ApprovalRequest {
        let (answer, _response) = mpsc::sync_channel(1);
        let rememberable = rememberable("shell", target);
        ApprovalRequest {
            tool: "shell".to_owned(),
            target: target.to_owned(),
            reason: "requires approval".to_owned(),
            rememberable,
            project_pattern: rememberable
                .then(|| rune_policy::approval::project_pattern("shell", target))
                .flatten(),
            preview: Vec::new(),
            header: None,
            cwd: Some("/w".to_owned()),
            answer,
        }
    }

    #[test]
    fn the_approval_menu_offers_a_project_rule_only_where_one_is_safe() {
        let keys = |target: &str| -> Vec<&str> {
            ApprovalMenu::for_request(&shell_request(target))
                .rows
                .iter()
                .map(|(key, _, _)| *key)
                .collect()
        };
        assert_eq!(
            keys("docker ps -a"),
            [
                "approve_once",
                "approve_session",
                "approve_always",
                "deny",
                "deny_with_message"
            ]
        );
        assert_eq!(
            ApprovalMenu::for_request(&shell_request("docker ps -a")).by_id("approve_always"),
            Some(ApprovalOutcome::AlwaysForProject)
        );
        // A consequential command is approved one run at a time.
        assert_eq!(
            keys("git push"),
            ["approve_once", "deny", "deny_with_message"]
        );
        // No safe pattern: remembered for the session only.
        assert_eq!(
            keys("docker ps; docker images"),
            [
                "approve_once",
                "approve_session",
                "deny",
                "deny_with_message"
            ]
        );
        let rows = ApprovalMenu::for_request(&shell_request("git push")).lines(
            &Theme::no_color(),
            ColorDepth::Ansi256,
            &rune_term::keys::Keymap::defaults(),
        );
        assert_eq!(
            rows,
            [
                "  y  run once",
                "  n  deny",
                "  tab  deny and say what to do instead"
            ]
        );
    }

    #[test]
    fn approval_keys_map_to_outcomes() {
        use rune_term::input::ChoiceKey;
        let mut menu = ApprovalMenu::for_request(&shell_request("docker ps -a"));
        for (id, expected) in [
            ("approve_once", ApprovalOutcome::RunOnce),
            ("approve_session", ApprovalOutcome::RememberForSession),
            ("approve_always", ApprovalOutcome::AlwaysForProject),
            ("deny", ApprovalOutcome::Deny),
        ] {
            assert_eq!(
                approval_key(ChoiceKey::Bound(id), &mut menu),
                ApprovalStep::Answer(expected)
            );
        }
        // An unbound character, such as `y` moved elsewhere by a key file,
        // does nothing.
        for ignored in ['y', 'Y', 'x', ' ', 'q'] {
            assert_eq!(
                approval_key(ChoiceKey::Char(ignored), &mut menu),
                ApprovalStep::Stay
            );
        }
        for interrupt in [KeyAction::Cancel, KeyAction::Interrupt] {
            assert_eq!(
                approval_key(ChoiceKey::Action(interrupt), &mut menu),
                ApprovalStep::Interrupt
            );
        }
        assert_eq!(
            approval_key(ChoiceKey::Action(KeyAction::ExternalEditor), &mut menu),
            ApprovalStep::Stay
        );
    }

    #[test]
    fn write_file_preview_diffs_an_existing_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
        std::fs::write(root.join("notes.txt"), "one\ntwo\nthree\n").expect("write");
        let arguments = serde_json::json!({ "path": "notes.txt", "content": "one\nTWO\nthree\n" });
        let rows = approval_preview("write_file", &arguments, &root, 80, true);
        let text = rows.join("\n");
        assert!(rows.iter().any(|row| row.contains("- two")), "{text}");
        assert!(rows.iter().any(|row| row.contains("+ TWO")), "{text}");
        assert!(!text.contains('\u{1b}'), "{text}");
        let long: String = (0..60).fold(String::new(), |mut text, n| {
            let _ = writeln!(text, "line {n}");
            text
        });
        let arguments = serde_json::json!({ "path": "notes.txt", "content": long });
        let rows = approval_preview("write_file", &arguments, &root, 80, true);
        assert!(rows.len() <= APPROVAL_PREVIEW_LINES + 1, "{rows:?}");
        assert!(
            rows.last()
                .is_some_and(|row| row.contains("more changed lines")),
            "{rows:?}"
        );
        let huge = "x\n".repeat(APPROVAL_PREVIEW_BYTES);
        let arguments = serde_json::json!({ "path": "notes.txt", "content": huge });
        assert_eq!(
            approval_preview("write_file", &arguments, &root, 80, true),
            [format!(
                "new content is {APPROVAL_PREVIEW_BYTES} lines; diff not shown"
            )]
        );
    }

    #[test]
    fn write_file_preview_shows_the_head_of_a_new_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
        let content: String = (1..=25).fold(String::new(), |mut text, n| {
            let _ = writeln!(text, "row {n}");
            text
        });
        let arguments = serde_json::json!({ "path": "new.txt", "content": content });
        let rows = approval_preview("write_file", &arguments, &root, 80, true);
        assert_eq!(rows[0], "new file, 25 lines");
        assert_eq!(rows[1], "+ row 1");
        assert_eq!(rows.len(), APPROVAL_PREVIEW_LINES + 1);
        assert_eq!(rows.last().map(String::as_str), Some("+ row 20"));
        let patch = serde_json::json!({
            "input": "*** Begin Patch\n*** Update File: a.txt\n@@\n-old\n+new\n*** End Patch\n",
        });
        let rows = approval_preview("apply_patch", &patch, &root, 80, true);
        assert!(rows.iter().any(|row| row.contains("- old")), "{rows:?}");
        assert!(rows.iter().any(|row| row.contains("+ new")), "{rows:?}");
        assert!(
            approval_preview(
                "shell",
                &serde_json::json!({"command": "ls"}),
                &root,
                80,
                true
            )
            .is_empty()
        );
        // An existing file outside the workspace is never read for a preview.
        let inner = root.join("inner");
        std::fs::create_dir(&inner).expect("inner");
        std::fs::write(root.join("secret.txt"), "hidden\n").expect("secret");
        let arguments = serde_json::json!({ "path": "../secret.txt", "content": "a\n" });
        assert_eq!(
            approval_preview("write_file", &arguments, &inner, 80, true),
            ["new content is 1 lines; diff not shown"]
        );
        let arguments = serde_json::json!({ "path": "../fresh.txt", "content": "a\n" });
        assert_eq!(
            approval_preview("write_file", &arguments, &inner, 80, true),
            ["new file, 1 line", "+ a"]
        );
    }

    #[test]
    fn the_save_question_shows_the_exact_rule() {
        let rule = project_rule_text("shell", "cargo test*", Utf8Path::new("/w"));
        assert_eq!(rule, "allow shell \"cargo test*\" in /w");
        assert_eq!(
            save_rule_rows(&rule),
            [
                "  allow shell \"cargo test*\" in /w",
                "",
                "  y  yes",
                "  n  no"
            ]
        );
        let answer = ApprovalAnswer::from(ApprovalOutcome::AlwaysForProject);
        assert!(answer.always);
        assert!(!ApprovalAnswer::from(ApprovalOutcome::RunOnce).always);
        // Chaining has no safe pattern, so `p` is not offered for it.
        let menu = ApprovalMenu::for_request(&shell_request("cargo test && rm -rf x"));
        assert_eq!(menu.by_id("approve_always"), None);
    }

    #[test]
    fn recovery_follows_the_error_code() {
        let error = |code, message: &str| RuneError::new(code, message.to_owned());
        assert_eq!(
            recovery(&error(ErrorCode::AuthenticationRequired, "401"), "openai"),
            Recovery::Connect("openai".to_owned())
        );
        // A 403 is about the account, so a new key is not the first thing to try.
        assert_eq!(
            recovery(
                &error(ErrorCode::AuthenticationRequired, "403").with_observed("http 403"),
                "openai"
            ),
            Recovery::Account("openai".to_owned())
        );
        assert_eq!(
            recovery(
                &error(
                    ErrorCode::NotFound,
                    "the endpoint returned HTTP 404: no model"
                ),
                "p"
            ),
            Recovery::Model
        );
        assert_eq!(
            recovery(&error(ErrorCode::NotFound, "no such session"), "p"),
            Recovery::None
        );
        assert_eq!(
            recovery(&error(ErrorCode::TooLarge, "too long"), "p"),
            Recovery::Compact
        );
        for code in [
            ErrorCode::RateLimited,
            ErrorCode::LimitExceeded,
            ErrorCode::TransportFailure,
            ErrorCode::Timeout,
            ErrorCode::IncompleteStream,
            ErrorCode::RequestRejected,
        ] {
            assert_eq!(
                recovery(&error(code, "x"), "p"),
                Recovery::Retry,
                "{code:?}"
            );
        }
        assert_eq!(
            recovery(&error(ErrorCode::Internal, "x"), "p"),
            Recovery::None
        );
        assert_eq!(
            recovery_row(&Recovery::Retry, "m").as_deref(),
            Some("enter retries   esc dismisses")
        );
        assert_eq!(
            recovery_row(&Recovery::Connect("openai".to_owned()), "m").as_deref(),
            Some("openai refused the credential; /connect stores a new key")
        );
        assert_eq!(
            recovery_row(&Recovery::Model, "gpt-x").as_deref(),
            Some("the endpoint does not serve gpt-x; /model picks another")
        );
        assert!(
            recovery_row(&Recovery::Compact, "m")
                .is_some_and(|row| row.contains("/compact summarises it, /new starts fresh"))
        );
        assert_eq!(recovery_row(&Recovery::None, "m"), None);
    }

    #[test]
    fn retry_row_text_counts_down() {
        let now = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1000);
        let mut retry = ProviderRetry {
            attempt: 2,
            max_attempts: 3,
            delay: Some(std::time::Duration::from_secs(3)),
            retry_at: Some(now + std::time::Duration::from_millis(2500)),
            kind: "rate_limited",
            unreachable_since: None,
        };
        assert_eq!(
            retry_row(&retry, now),
            "rate limited, retrying in 3s (attempt 2 of 3)"
        );
        assert_eq!(
            retry_row(&retry, now + std::time::Duration::from_millis(1600)),
            "rate limited, retrying in 1s (attempt 2 of 3)"
        );
        assert_eq!(
            retry_row(&retry, now + std::time::Duration::from_secs(9)),
            "rate limited, retrying in 0s (attempt 2 of 3)"
        );
        retry.kind = "unavailable";
        assert_eq!(
            retry_row(&retry, now),
            "provider error, retrying in 3s (attempt 2 of 3)"
        );
        retry.kind = "unreachable";
        retry.unreachable_since = Some(std::time::Instant::now());
        assert!(
            retry_row(&retry, now).starts_with("offline, retrying ("),
            "{}",
            retry_row(&retry, now)
        );
    }

    #[test]
    fn enter_on_an_empty_draft_retries_only_retryable_failures() {
        let retryable = ("hello".to_owned(), Recovery::Retry);
        assert_eq!(
            retry_on_enter("", Some(&retryable)).as_deref(),
            Some("hello")
        );
        assert_eq!(
            retry_on_enter("  ", Some(&retryable)).as_deref(),
            Some("hello")
        );
        // A draft is sent as itself, not as the retry.
        assert_eq!(retry_on_enter("queued text", Some(&retryable)), None);
        let refused = ("hello".to_owned(), Recovery::Connect("p".to_owned()));
        assert_eq!(retry_on_enter("", Some(&refused)), None);
        let interrupted = ("hello".to_owned(), Recovery::None);
        assert_eq!(retry_on_enter("", Some(&interrupted)), None);
        assert_eq!(retry_on_enter("", None), None);
    }

    #[test]
    fn denial_text_carries_the_user_message() {
        use rune_term::input::ChoiceKey;
        assert_eq!(
            denial_reason("requires approval", "shell", Some("use make test instead")),
            "requires approval; the user denied this command and said: use make test instead"
        );
        assert_eq!(
            denial_reason("outside the workspace", "write_file", None),
            "outside the workspace; the user denied this change"
        );
        assert_eq!(
            denial_reason("r", "web_fetch", None),
            "r; the user denied this call"
        );
        assert_eq!(denial_row(Some("no")), "denied: no");
        assert_eq!(denial_row(None), "denied");
        let mut menu = ApprovalMenu::for_request(&shell_request("ls"));
        assert_eq!(
            approval_key(ChoiceKey::Bound("deny_with_message"), &mut menu),
            ApprovalStep::Comment
        );
        // The tab row can also be reached with the arrows.
        for _ in 0..6 {
            let _ = approval_key(ChoiceKey::Action(KeyAction::Down), &mut menu);
        }
        assert_eq!(
            approval_key(ChoiceKey::Action(KeyAction::Submit), &mut menu),
            ApprovalStep::Comment
        );
    }

    #[test]
    fn enter_needs_an_arrow_first() {
        use rune_term::input::ChoiceKey;
        let mut menu = ApprovalMenu::for_request(&shell_request("ls"));
        let enter = ChoiceKey::Action(KeyAction::Submit);
        assert_eq!(approval_key(enter, &mut menu), ApprovalStep::Stay);
        assert_eq!(menu.highlight, None);
        // The first arrow shows the highlight on deny without moving it.
        assert_eq!(
            approval_key(ChoiceKey::Action(KeyAction::Down), &mut menu),
            ApprovalStep::Stay
        );
        assert_eq!(menu.highlight, Some(menu.deny_row()));
        let rows = menu.lines(
            &Theme::no_color(),
            ColorDepth::Ansi256,
            &rune_term::keys::Keymap::defaults(),
        );
        assert!(rows.iter().any(|row| row == "> n  deny"), "{rows:?}");
        assert_eq!(
            approval_key(enter, &mut menu),
            ApprovalStep::Answer(ApprovalOutcome::Deny)
        );
        let mut menu = ApprovalMenu::for_request(&shell_request("ls"));
        for _ in 0..4 {
            let _ = approval_key(ChoiceKey::Action(KeyAction::Up), &mut menu);
        }
        assert_eq!(
            approval_key(enter, &mut menu),
            ApprovalStep::Answer(ApprovalOutcome::RunOnce)
        );
    }

    #[test]
    fn a_is_ignored_when_not_rememberable() {
        use rune_term::input::ChoiceKey;
        let mut menu = ApprovalMenu::for_request(&shell_request("git push origin main"));
        assert_eq!(
            approval_key(ChoiceKey::Char('a'), &mut menu),
            ApprovalStep::Stay
        );
        assert_eq!(
            approval_key(ChoiceKey::Char('p'), &mut menu),
            ApprovalStep::Stay
        );
        // No session choice is offered, and running it takes Enter after y.
        assert_eq!(menu.hint(), "y then enter runs it   n deny   tab comment");
        let offered = ApprovalMenu::for_request(&shell_request("ls"));
        assert_eq!(offered.hint(), "y once   a session   n deny   tab comment");
    }

    #[test]
    fn destructive_actions_get_the_warning_label() {
        let lines = approval_lines(&shell_request("git push origin main"), 80);
        assert_eq!(
            lines,
            [
                "warning: shell wants to run:",
                "  git push origin main",
                "  in /w"
            ]
        );
        let lines = approval_lines(&shell_request("ls -la"), 80);
        assert_eq!(lines, ["shell wants to run:", "  ls -la", "  in /w"]);
        let (answer, _response) = mpsc::sync_channel(1);
        let edit = ApprovalRequest {
            tool: "write_file".to_owned(),
            target: "src/main.rs".to_owned(),
            reason: "outside the workspace".to_owned(),
            rememberable: true,
            project_pattern: None,
            preview: Vec::new(),
            header: None,
            cwd: None,
            answer,
        };
        assert_eq!(
            approval_lines(&edit, 80),
            [
                "write_file wants to change src/main.rs:",
                "  why: outside the workspace"
            ]
        );
    }

    #[test]
    fn an_unextendable_file_is_left_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
        let config = root.join("config.toml");
        let before = "permission = { rules = [] }\n";
        rune_core::paths::write_private(&config, before).expect("config");
        let host = project_rule_host(&config);
        let err = host
            .save_project_rule("shell", "docker ps -a")
            .expect_err("refused");
        assert_eq!(
            err.message(),
            format!(
                "could not save the rule: {config} cannot be extended automatically; add it by hand"
            )
        );
        let hint = err.hint().expect("hint");
        assert!(
            hint.starts_with("[[permission.rules]]\ntool = \"shell\""),
            "{hint}"
        );
        assert!(hint.contains("match = \"docker ps *\""), "{hint}");
        assert_eq!(std::fs::read_to_string(&config).expect("read"), before);
        assert_eq!(host.decide("shell", Some("docker ps")).0, Outcome::Ask);
    }

    #[test]
    fn approval_lines_escape_control_characters() {
        let (answer, _response) = mpsc::sync_channel(1);
        let request = ApprovalRequest {
            tool: "shell".to_owned(),
            target: "printf 'a\\b'\n\t\u{1b}[2J\u{202e}TAIL-END".to_owned(),
            reason: "no rule allows it".to_owned(),
            rememberable: true,
            project_pattern: None,
            preview: Vec::new(),
            header: None,
            cwd: None,
            answer,
        };
        let lines = approval_lines(&request, 80).join("\n");
        assert!(
            lines.contains("\\n\\t\\u{1b}[2J\\u{202e}TAIL-END"),
            "{lines}"
        );
        assert!(lines.contains("a\\\\b"), "{lines}");
        assert!(!lines.contains('\u{1b}'));
        assert!(!lines.contains('"'), "{lines}");
        let narrow = approval_lines(&request, 12);
        assert!(
            narrow
                .iter()
                .all(|line| rune_term::width::str_width(line) <= 12)
        );
        // The whole command is shown, never clipped.
        let joined: String = narrow.iter().map(|line| line.trim_start()).collect();
        assert!(joined.contains("TAIL-END"), "{narrow:?}");
    }

    #[test]
    fn an_approval_prompt_that_cannot_be_displayed_denies() {
        let host = test_host();
        let (answer, _response) = mpsc::sync_channel(1);
        let request = ApprovalRequest {
            tool: "shell".to_owned(),
            target: "touch AUDIT_SHELL_OK".to_owned(),
            reason: "no rule allows it".to_owned(),
            rememberable: true,
            project_pattern: None,
            preview: Vec::new(),
            header: None,
            cwd: None,
            answer,
        };
        let mut reader = rune_term::input::KeyReader::new();
        assert_eq!(
            collect_approval(&request, &host, &mut reader).outcome,
            ApprovalOutcome::Deny
        );
    }

    #[test]
    fn question_input_unavailable_or_closed_never_selects_an_answer() {
        let answerer = TerminalQuestions::default();
        let context = ExecutionContext::new(Utf8PathBuf::from("/tmp"));
        let questions = [fixture_question()];
        assert_eq!(
            answerer
                .ask(&questions, &context)
                .expect_err("unavailable")
                .code(),
            ErrorCode::InputRequired
        );
        let (requests, pending) = mpsc::channel();
        *answerer.requests.lock().expect("lock") = Some(requests);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| answerer.ask(&questions, &context));
            let request = pending
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("question request");
            assert_eq!(request.questions, questions);
            drop(request);
            assert_eq!(
                worker.join().expect("worker").expect_err("closed").code(),
                ErrorCode::InputRequired
            );
        });
        drop(pending);
        assert_eq!(
            answerer
                .ask(&questions, &context)
                .expect_err("disconnected")
                .code(),
            ErrorCode::InputRequired
        );
    }

    #[test]
    fn cancellation_wakes_a_worker_waiting_for_question_input() {
        for cancel_context in [false, true] {
            let answerer = TerminalQuestions::default();
            let context = ExecutionContext::new(Utf8PathBuf::from("/tmp"));
            let questions = [fixture_question()];
            let (requests, pending) = mpsc::channel();
            *answerer.requests.lock().expect("lock") = Some(requests);
            std::thread::scope(|scope| {
                let worker = scope.spawn(|| answerer.ask(&questions, &context));
                let _request = pending
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .expect("question request");
                if cancel_context {
                    context.cancellation().cancel();
                } else {
                    answerer.cancellation.cancel();
                }
                assert_eq!(
                    worker
                        .join()
                        .expect("worker")
                        .expect_err("cancelled")
                        .code(),
                    ErrorCode::Cancelled
                );
            });
        }
    }

    #[test]
    fn question_choices_keep_indices_and_sanitize_displayed_text() {
        let mut question = fixture_question();
        question.text.push_str("\u{1b}[2JTAIL-END");
        question.options[0].label = "Beta".to_owned();
        question.options[1].description = Some("\u{1b}]52;c;clipboard\u{7}details".to_owned());
        let lines = question_lines(&question, 12);
        assert!(!lines.join("").contains('\u{1b}'));
        assert!(lines.join("").contains("TAIL-END"));
        assert!(lines.join("").contains("details"));
        assert!(
            lines
                .iter()
                .all(|line| rune_term::width::str_width(line) <= 12)
        );
        let mut picker = rune_term::picker::Picker::new(
            "question",
            question
                .options
                .iter()
                .map(|option| option.label.clone())
                .collect(),
            2,
        );
        let host = test_host();
        assert_eq!(question_key(KeyAction::Down, &mut picker, &host), None);
        assert_eq!(question_key(KeyAction::Ignored, &mut picker, &host), None);
        assert_eq!(question_key(KeyAction::Submit, &mut picker, &host), Some(1));
        assert!(!host.cancellation.is_cancelled());
    }

    #[test]
    fn a_question_that_cannot_be_displayed_requires_input() {
        let host = test_host();
        let mut reader = rune_term::input::KeyReader::new();
        let error = collect_questions(&[fixture_question()], &host, &mut reader)
            .expect_err("cannot display the question");
        assert_eq!(error.code(), ErrorCode::InputRequired);
    }

    #[test]
    fn the_status_line_names_the_model_and_the_mode() {
        let host = test_host();
        let line = host.status_line(120);
        assert!(line.contains("test"), "{line}");
        assert!(line.contains("auto"), "{line}");
        assert!(line.contains("ctx"), "{line}");
    }

    #[test]
    fn the_status_line_reports_the_context_already_spent() {
        let host = test_host();
        let before = host.status_line(120);
        assert!(before.contains("ctx 0%"), "{before}");
        host.record_context_size(64_000);
        let after = host.status_line(120);
        assert!(
            !after.contains("ctx 0%"),
            "usage was not reflected: {after}"
        );
    }

    #[test]
    fn live_usage_supersedes_the_resume_estimate_and_new_clears_its_source() {
        let host = test_host();
        host.context_used
            .store(1234, std::sync::atomic::Ordering::Relaxed);
        *host.context_source.lock().expect("source") = Some("saved usage");
        assert!(host.status_line(120).contains("ctx ~1.2k (saved usage)"));
        assert!(render_status(&host.info("p", "e")).contains("saved usage (estimate)"));
        host.record_context_size(0);
        assert!(host.status_line(120).contains("saved usage"));
        host.record_context_size(1000);
        let info = host.info("p", "e");
        assert_eq!(info.context_used, 1000);
        assert_eq!(info.context_source, None);
        assert!(!host.status_line(120).contains("saved usage"));
        *host.context_source.lock().expect("source") = Some("history bytes");
        host.forget_context();
        let info = host.info("p", "e");
        assert_eq!(info.context_used, 0);
        assert_eq!(info.context_source, None);
    }

    #[test]
    fn missing_or_partial_usage_is_estimated_and_explicit_zero_is_reported() {
        use rune_net::stream::Usage;

        let host = test_host();
        let mut history = History::new();
        host.estimate_context(&history).expect("initial estimate");
        let initial = host.info("p", "e");
        assert!(initial.context_used > 0);
        assert_eq!(initial.context_source, Some("request bytes"));
        assert!(render_status(&initial).contains("request bytes (estimate)"));
        assert!(host.status_line(120).contains("(request bytes)"));

        history.push_user("fixture question");
        history.push_assistant(vec![rune_net::message::ContentPart::Text {
            text: "fixture answer".to_owned(),
        }]);
        let reported = Usage {
            input_tokens: Some(1234),
            output_tokens: Some(66),
            ..Usage::default()
        };
        host.record_context_usage(&history, &reported)
            .expect("usage");
        assert_eq!(host.info("p", "e").context_used, 1300);
        assert!(render_status(&host.info("p", "e")).contains("context source provider-reported"));
        assert!(host.status_line(120).contains("(provider-reported)"));

        for usage in [
            Usage::default(),
            Usage {
                input_tokens: Some(1234),
                ..Usage::default()
            },
            Usage {
                output_tokens: Some(66),
                ..Usage::default()
            },
        ] {
            host.record_context_usage(&history, &usage)
                .expect("estimate");
            let info = host.info("p", "e");
            assert!(info.context_used > initial.context_used);
            assert_eq!(info.context_source, Some("request bytes"));
            assert!(!host.status_line(120).contains("provider-reported"));
        }
        host.record_context_usage(
            &history,
            &Usage {
                input_tokens: Some(0),
                output_tokens: Some(0),
                ..Usage::default()
            },
        )
        .expect("zero report");
        assert_eq!(host.info("p", "e").context_used, 0);
        assert_eq!(host.info("p", "e").context_source, None);
        assert!(host.status_line(120).contains("(provider-reported)"));
    }

    #[test]
    fn context_usage_is_the_size_of_the_conversation_not_a_running_sum() {
        // Every turn resends the whole conversation, so an input count already
        // contains the earlier turns. Summing them counts the same history once
        // per turn, which is what made a session appear to fill its window
        // several times over.
        let host = test_host();
        host.record_context_size(8_000);
        host.record_context_size(8_400);
        host.record_context_size(8_900);
        assert_eq!(
            host.context_used.load(std::sync::atomic::Ordering::Relaxed),
            8_900,
            "the readings were summed rather than taken as a high-water mark"
        );
    }

    #[test]
    fn a_shrinking_reading_never_lowers_the_reported_size() {
        // A turn that reports fewer input tokens than the last is not the
        // conversation getting smaller; taking the smaller value would hide the
        // history that is still being sent.
        let host = test_host();
        host.record_context_size(9_000);
        host.record_context_size(7_000);
        assert_eq!(
            host.context_used.load(std::sync::atomic::Ordering::Relaxed),
            9_000
        );
    }

    #[test]
    fn a_declared_model_window_is_used_and_an_undeclared_one_is_unknown() {
        // A model that accepts a million tokens must not be budgeted against a
        // hundred and twenty-eight thousand, which reports a nearly empty
        // window as a fifth full.
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8");
        let paths = Paths::resolve(Some(root.as_str()), None, None, None, Some(root.as_str()));
        let settings = Settings {
            context_window: Some(1_000_000),
            ..Settings::default()
        };
        let limits = crate::model_limits::resolve(&settings, &paths, &settings.model, None);
        assert_eq!(limits.context_window, Some(1_000_000));

        // Without a declaration the window is unknown rather than a guess,
        // because guessing high would let a conversation grow past what the
        // model accepts and guessing low truncates it.
        let undeclared = Settings::default();
        let limits = crate::model_limits::resolve(&undeclared, &paths, &undeclared.model, None);
        assert_eq!(limits.context_window, None);
    }

    #[test]
    fn a_loaded_zero_context_window_cannot_create_a_zero_capacity_session() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = Utf8PathBuf::from_path_buf(dir.path().join("config.toml")).expect("utf8");
        std::fs::write(
            &path,
            "provider = 'anthropic'\n[models.anthropic]\nid = 'small'\ncontext_window = 0\n",
        )
        .expect("write");
        let settings = rune_core::config::load(
            None,
            Some(&path),
            &rune_core::config::EnvironmentOverrides::default(),
        );
        assert!(settings.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == ErrorCode::InvalidField
                && diagnostic.key.as_deref() == Some("models.anthropic.context_window")
        }));
        // The zero is dropped, so the window is unknown rather than empty.
        let limits = crate::model_limits::resolve(
            &settings,
            &Paths::resolve(
                Some(dir.path().to_str().expect("utf8")),
                None,
                None,
                None,
                Some(dir.path().to_str().expect("utf8")),
            ),
            &settings.model,
            None,
        );
        assert_eq!(limits.context_window, None);
    }

    #[test]
    fn a_colorless_terminal_cannot_be_forced_into_color() {
        // Capability beats preference: the setting expresses a wish, the
        // terminal states what it accepts, and the terminal wins.
        let settings = Settings::default();
        let paths = test_paths();
        let (theme, _) = resolve_theme_for(&settings, &paths, true, false);
        assert_eq!(theme.base(), Theme::no_color().base());

        // The same configuration with a terminal that accepts color does take
        // the configured theme, which is what shows the capability is the input
        // rather than the configuration.
        let (with_color, _) = resolve_theme_for(&settings, &paths, false, false);
        assert_ne!(with_color.base(), Theme::no_color().base());
    }

    #[test]
    fn a_light_terminal_gets_the_light_theme_and_a_broken_one_warns() {
        let mut settings = Settings::default();
        let (theme, warning) = resolve_theme_for(&settings, &test_paths(), false, true);
        assert_eq!(theme, Theme::light());
        assert!(warning.is_none());
        // A theme directory of its own: the shared fixture root is used by
        // other tests running at the same time.
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = Paths::resolve(
            Some(root.as_str()),
            None,
            None,
            None,
            Some(root.join("s").as_str()),
        );
        let themes = paths.config_root.join("themes");
        std::fs::create_dir_all(&themes).expect("themes");
        std::fs::write(
            themes.join("mine.toml"),
            "base = \"dark\"\ncolour = \"#fff\"\n",
        )
        .expect("theme");
        settings.theme = Some("mine".to_owned());
        let (theme, warning) = resolve_theme_for(&settings, &paths, false, false);
        assert_eq!(theme, Theme::dark());
        let warning = warning.expect("a warning");
        assert!(
            warning.starts_with("theme mine: unknown theme slot `colour`"),
            "{warning}"
        );
        assert!(warning.ends_with("; using dark"), "{warning}");
    }

    fn theme_paths() -> (tempfile::TempDir, Paths) {
        let root = tempfile::tempdir().expect("tempdir");
        let base = Utf8PathBuf::from_path_buf(root.path().to_owned()).expect("utf8");
        let paths = Paths {
            config_root: base.join("config"),
            state_root: base.join("state"),
            data_root: base.join("data"),
        };
        rune_core::paths::create_dir_private(&paths.config_root).expect("config");
        (root, paths)
    }

    #[test]
    fn a_theme_command_switches_and_saves() {
        let (_root, paths) = theme_paths();
        let mut host = test_host();
        host.theme = Mutex::new(Theme::dark());
        let reply = set_theme_named(&host, &paths, "light");
        assert_eq!(reply, "theme light");
        assert_eq!(host.theme(), Theme::light());
        let saved = std::fs::read_to_string(paths.config_file(None)).expect("config");
        assert!(saved.contains("theme = \"light\""), "{saved}");
    }

    #[test]
    fn an_unknown_theme_name_keeps_the_current_theme() {
        let (_root, paths) = theme_paths();
        let mut host = test_host();
        host.theme = Mutex::new(Theme::dark());
        let reply = set_theme_named(&host, &paths, "../elsewhere");
        assert!(reply.contains("is a path, not a theme name"), "{reply}");
        assert_eq!(host.theme(), Theme::dark());
        assert!(!paths.config_file(None).exists());
        // A colourless terminal stays colourless, whatever is named.
        host.theme = Mutex::new(Theme::no_color());
        assert_eq!(set_theme_named(&host, &paths, "ansi"), "theme ansi");
        assert_eq!(host.theme(), Theme::no_color());
    }

    #[test]
    fn no_color_overrides_the_named_high_contrast_theme() {
        let settings = Settings {
            theme: Some("high-contrast".to_owned()),
            ..Settings::default()
        };
        let paths = test_paths();
        assert_eq!(
            resolve_theme_for(&settings, &paths, false, false).0,
            Theme::high_contrast()
        );
        let (theme, _) = resolve_theme_for(&settings, &paths, true, false);
        assert_eq!(theme, Theme::no_color());
        for slot in rune_term::theme::SLOTS {
            for depth in ColorDepth::ALL {
                assert!(theme.sgr(slot, depth).is_empty());
            }
        }
    }

    #[test]
    fn the_shell_reports_an_unknown_command_without_leaving() {
        let mut output = Vec::new();
        let action = handle_command(
            "nope",
            "",
            &empty_commands(),
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        assert_eq!(action, Handled::Continue);
        let text = String::from_utf8_lossy(&output);
        assert!(text.contains("unknown command"), "{text}");
        assert!(text.contains("/help"), "{text}");
    }

    #[test]
    fn naming_a_model_inline_asks_for_a_switch() {
        let mut output = Vec::new();
        let action = handle_command(
            "model",
            "vendor/name",
            &empty_commands(),
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        assert_eq!(action, Handled::SetModel("vendor/name".to_owned()));
    }

    #[test]
    fn the_plural_models_spelling_means_the_same_thing() {
        // Reaching for the plural is what most people do first, and refusing it
        // would teach nothing.
        let mut output = Vec::new();
        let action = handle_command(
            "models",
            "",
            &empty_commands(),
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        assert_eq!(action, Handled::PickModel);

        let mut output = Vec::new();
        let action = handle_command(
            "models",
            "beta-1",
            &empty_commands(),
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        assert_eq!(action, Handled::SetModel("beta-1".to_owned()));
    }

    #[test]
    fn a_bare_model_command_asks_for_the_picker() {
        // The whole point of the command without an argument is the list, so a
        // bare invocation must not be read as switching to the empty model.
        let mut output = Vec::new();
        let action = handle_command(
            "model",
            "   ",
            &empty_commands(),
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        assert_eq!(action, Handled::PickModel);
    }

    #[test]
    fn switching_the_model_changes_what_the_session_sends() {
        let host = test_host();
        assert_eq!(host.model(), "test");
        host.set_model("other/model", None, None);
        assert_eq!(host.model(), "other/model");
    }

    #[test]
    fn a_reported_window_is_adopted_when_none_was_configured() {
        // Without this the session budgets against the compiled default, which
        // understates a large model so badly that it looks nearly full before
        // anything has been said.
        let host = test_host();
        assert_eq!(
            host.context_limit
                .load(std::sync::atomic::Ordering::Relaxed),
            rune_net::catalog::DEFAULT_CONTEXT_WINDOW
        );
        host.adopt_context_window(Some(1_000_000), false);
        assert_eq!(
            host.context_limit
                .load(std::sync::atomic::Ordering::Relaxed),
            1_000_000
        );
    }

    #[test]
    fn a_configured_window_is_not_overridden_by_the_endpoint() {
        // A user who declared a window is describing the model they selected,
        // and an endpoint may advertise a figure that counts only part of the
        // conversation, so their choice wins.
        let host = test_host();
        let before = host
            .context_limit
            .load(std::sync::atomic::Ordering::Relaxed);
        host.adopt_context_window(Some(9_999_999), true);
        assert_eq!(
            host.context_limit
                .load(std::sync::atomic::Ordering::Relaxed),
            before
        );
    }

    #[test]
    fn an_absent_or_zero_reported_window_leaves_the_limit_alone() {
        let host = test_host();
        let before = host
            .context_limit
            .load(std::sync::atomic::Ordering::Relaxed);
        host.adopt_context_window(None, false);
        host.adopt_context_window(Some(0), false);
        assert_eq!(
            host.context_limit
                .load(std::sync::atomic::Ordering::Relaxed),
            before
        );
    }

    #[test]
    fn switching_the_model_moves_the_context_window_only_when_one_is_known() {
        // A window carried over from a larger model understates how full a
        // smaller one is, but inventing one is worse, so an unknown window is
        // left as it stands.
        let host = test_host();
        let before = host
            .context_limit
            .load(std::sync::atomic::Ordering::Relaxed);
        host.set_model("small", None, None);
        assert_eq!(
            host.context_limit
                .load(std::sync::atomic::Ordering::Relaxed),
            before
        );
        host.set_model("large", Some(1_000_000), None);
        assert_eq!(
            host.context_limit
                .load(std::sync::atomic::Ordering::Relaxed),
            1_000_000
        );
        // A zero means nothing is known, not a window of nothing.
        host.set_model("zero", Some(0), None);
        assert_eq!(
            host.context_limit
                .load(std::sync::atomic::Ordering::Relaxed),
            1_000_000
        );
    }

    #[test]
    fn the_status_command_names_the_model_in_effect() {
        let host = test_host();
        host.set_model("picked/model", None, None);
        let info = host.info("chat_completions", "https://example.invalid/v1");
        let rendered = render_status(&info);
        assert!(rendered.contains("picked/model"), "{rendered}");
        assert!(rendered.contains("chat_completions"), "{rendered}");
        assert!(rendered.contains("sessiontest1"), "{rendered}");
    }

    #[test]
    fn the_status_command_names_the_terminal_after_the_workspace() {
        let mut host = test_host();
        host.caps.name = Some("FakeTerm(1.0)".to_owned());
        host.caps.background = Some((0x1e, 0x1e, 0x1e));
        let rendered = render_status(&host.info("p", "e"));
        let rows: Vec<&str> = rendered.lines().collect();
        let at = rows
            .iter()
            .position(|row| row.starts_with("workspace "))
            .expect("workspace row");
        assert_eq!(
            rows[at + 1],
            "terminal       FakeTerm(1.0); background #1e1e1e (dark); synchronized output \
             unknown; kitty keyboard no; tmux no; ssh no"
        );
    }

    #[test]
    fn the_status_command_names_the_colour_depth() {
        for depth in ColorDepth::ALL {
            let mut info = test_info();
            info.depth = depth;
            let rendered = render_status(&info);
            let workspace = rendered.find("workspace      /w").expect("workspace row");
            let colors = rendered
                .find(&format!("colors         {}\n", depth.name()))
                .expect("colors row");
            assert!(workspace < colors, "{rendered}");
        }
    }

    #[test]
    fn no_deeper_escape_than_the_depth_is_written() {
        let themes = [
            Theme::dark(),
            Theme::light(),
            Theme::high_contrast(),
            Theme::no_color(),
        ];
        for theme in themes {
            for depth in ColorDepth::ALL {
                let written = fixture_transcript(&theme, depth);
                let context = format!("{:?} at {depth:?}", theme.base());
                let codes = sgr_codes(&written);
                assert!(!codes.is_empty(), "{context}: no styling at all");
                let colored = codes.iter().any(|code| {
                    code.starts_with("38;") || code.starts_with("48;") || basic_color_code(code)
                });
                match depth {
                    ColorDepth::TrueColor | ColorDepth::Ansi256 | ColorDepth::Ansi16
                        if theme.base() != rune_term::theme::Base::Mono =>
                    {
                        assert!(colored, "{context}: no color written");
                    }
                    _ => {}
                }
                for code in &codes {
                    match depth {
                        ColorDepth::TrueColor => {}
                        ColorDepth::Ansi256 => {
                            assert!(
                                !code.contains("38;2;") && !code.contains("48;2;"),
                                "{context}: {code}"
                            );
                        }
                        ColorDepth::Ansi16 => {
                            for deep in ["38;5;", "48;5;", "38;2;", "48;2;"] {
                                assert!(!code.contains(deep), "{context}: {code}");
                            }
                        }
                        ColorDepth::None => {
                            assert!(
                                !code.contains("38;")
                                    && !code.contains("48;")
                                    && !basic_color_code(code),
                                "{context}: {code}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// Returns the bytes a turn with tool rows, an edit diff, a Markdown answer,
    /// a failure notice and the footer writes with one theme and depth.
    fn fixture_transcript(theme: &Theme, depth: ColorDepth) -> String {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let mut host = test_host();
        host.theme = Mutex::new(theme.clone());
        host.depth = depth;
        *host.screen.live_out.lock().expect("lock") =
            Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes)))));
        host.emit(Event::ToolFinished {
            call: turn::PreparedCall {
                id: "c1".to_owned(),
                name: "read_file".to_owned(),
                arguments: r#"{"path":"src/lib.rs"}"#.to_owned(),
            },
            output: ToolOutput::success("     1\ta\n     2\tb\n"),
            elapsed: std::time::Duration::from_millis(2),
        });
        host.emit(Event::ToolFinished {
            call: turn::PreparedCall {
                id: "c2".to_owned(),
                name: "edit_file".to_owned(),
                arguments: serde_json::json!({
                    "path": "src/lib.rs",
                    "old_string": "keep\nold line",
                    "new_string": "keep\nnew line",
                })
                .to_string(),
            },
            output: ToolOutput::success("edited src/lib.rs (1 replacement, +1 -1, line 2)"),
            elapsed: std::time::Duration::from_millis(3),
        });
        host.emit(Event::ToolFinished {
            call: turn::PreparedCall {
                id: "c3".to_owned(),
                name: "read_file".to_owned(),
                arguments: r#"{"path":"missing.rs"}"#.to_owned(),
            },
            output: ToolOutput::failure("missing.rs does not exist"),
            elapsed: std::time::Duration::from_millis(1),
        });
        let mut written = String::from_utf8_lossy(&bytes.lock().expect("lock")).into_owned();
        let answer = "# Plan\n\nSome **bold** and `code` with a [link](https://a.test).\n\n\
                      ```rust\nfn main() { let x = 1; // note\n}\n```\n\n- one\n- two\n";
        written.push_str(&render_entries(&[Entry::assistant(answer)], &host).join("\r\n"));
        let err = RuneError::new(ErrorCode::InvalidField, "the provider refused the request")
            .with_hint("check the model name");
        written.push_str(&report_failed_turn(&err, &host, None, "test").join("\r\n"));
        written.push_str(&host.status_line(100));
        written
    }

    /// Returns the parameters of every SGR sequence in a byte string.
    fn sgr_codes(text: &str) -> Vec<String> {
        let mut codes = Vec::new();
        let mut rest = text;
        while let Some(start) = rest.find("\u{1b}[") {
            let after = &rest[start.saturating_add(2)..];
            let end = after
                .find(|ch: char| !(ch.is_ascii_digit() || ch == ';' || ch == ':'))
                .unwrap_or(after.len());
            if after[end..].starts_with('m') {
                codes.push(format!("{};", &after[..end]));
            }
            rest = &after[end..];
        }
        codes
    }

    /// Returns true when an SGR parameter list holds a basic color code.
    fn basic_color_code(code: &str) -> bool {
        let params: Vec<u16> = code
            .split(';')
            .filter_map(|param| param.parse().ok())
            .collect();
        let mut index = 0;
        while let Some(param) = params.get(index) {
            match param {
                38 | 48 => {
                    // Skip the extended color's own arguments.
                    let skip = if params.get(index.saturating_add(1)) == Some(&2) {
                        5
                    } else {
                        3
                    };
                    index = index.saturating_add(skip);
                    continue;
                }
                30..=37 | 40..=47 | 90..=97 | 100..=107 => return true,
                _ => {}
            }
            index = index.saturating_add(1);
        }
        false
    }

    #[test]
    fn a_status_line_never_prints_the_credential() {
        // The endpoint carries the credential beside its address, so a status
        // row built from the wrong field would leak the key to the screen.
        let host = test_host();
        let info = host.info("chat_completions", "https://example.invalid/v1");
        let rendered = render_status(&info);
        assert!(!rendered.contains("sk-"), "{rendered}");
    }

    #[test]
    fn the_status_command_names_an_unknown_window_rather_than_a_share_of_it() {
        let mut info = test_info();
        info.context_limit = 0;
        info.context_used = 500;
        let rendered = render_status(&info);
        assert!(rendered.contains("window unknown"), "{rendered}");
        assert!(!rendered.contains('%'), "{rendered}");
    }

    #[test]
    fn the_cost_command_counts_only_what_was_reported() {
        // An absent count must not be added as zero, or a provider that reports
        // nothing looks like a provider that charged nothing.
        let mut totals = Totals::default();
        assert_eq!(
            render_cost(&test_info_with(totals.clone())),
            "no requests have been made in this session yet"
        );
        for (input_tokens, output_tokens) in [(Some(1200), Some(450)), (None, Some(50))] {
            let usage = rune_net::stream::Usage {
                input_tokens,
                output_tokens,
                ..rune_net::stream::Usage::default()
            };
            totals.record(None, "p", "m", &usage, None);
        }
        let rendered = render_cost(&test_info_with(totals));
        assert!(
            rendered.starts_with("cost unknown this session (2 requests, 1.2k in, 500 out)"),
            "{rendered}"
        );
    }

    /// Answers every POST with a short Anthropic stream and keeps each body.
    fn warming_listener() -> (
        u16,
        Arc<Mutex<Vec<serde_json::Value>>>,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        use std::io::{BufRead as _, Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("addr").port();
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (kept, stop) = (Arc::clone(&bodies), Arc::clone(&done));
        std::thread::spawn(move || {
            let reply = crate::helper_usage::fixture::anthropic_reply("", "max_tokens");
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).expect("blocking");
                let mut reader = std::io::BufReader::new(stream.try_clone().expect("clone"));
                let mut length = 0_usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).expect("header");
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().expect("length");
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).expect("body");
                kept.lock()
                    .expect("bodies")
                    .push(serde_json::from_slice(&body).expect("json body"));
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
            }
        });
        (port, bodies, done)
    }

    /// A Claude session with warming on, whose last request is already sent.
    fn warming_host(port: u16) -> (SessionHost, History) {
        let mut host = test_host();
        host.permission_settings.cache_warming = true;
        host.dialect = Box::new(rune_net::anthropic::Anthropic);
        *lock_value(&host.endpoint) = Endpoint::new(format!("http://127.0.0.1:{port}"), "k");
        let mut history = History::new();
        history.push_user("first question");
        prepare_next(&host, &mut history);
        (host, history)
    }

    #[test]
    fn warming_pings_at_most_six_times() {
        let (port, bodies, done) = warming_listener();
        let (host, _history) = warming_host(port);
        let sent = host.start_warming().expect("warming starts").join();
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(sent.expect("thread"), 6);
        let bodies = bodies.lock().expect("bodies");
        assert_eq!(bodies.len(), 6);
        let plan = host.last_plan.lock().expect("plan").clone().expect("kept");
        let mut sent_body = rune_net::anthropic::Anthropic
            .build_request(&plan)
            .expect("body");
        sent_body["max_tokens"] = serde_json::json!(1);
        for body in bodies.iter() {
            assert_eq!(body["max_tokens"], 1);
            assert_eq!(body, &sent_body, "only the output ceiling changes");
        }
        let recorded = host.helper_usage.drain();
        assert_eq!(recorded.len(), 6);
        assert!(
            recorded
                .iter()
                .all(|(kind, model, _)| *kind == HelperKind::CacheWarming && model == "test")
        );
    }

    #[test]
    fn a_real_request_stops_warming() {
        let (port, bodies, done) = warming_listener();
        let (mut host, mut history) = warming_host(port);
        host.warm_interval = std::time::Duration::from_millis(300);
        let warming = host.start_warming().expect("warming starts");
        let started = std::time::Instant::now();
        while bodies.lock().expect("bodies").is_empty() {
            assert!(started.elapsed().as_secs() < 10, "no ping arrived");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        history.push_user("second question");
        prepare_next(&host, &mut history);
        assert_eq!(warming.join().expect("thread"), 1);
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(bodies.lock().expect("bodies").len(), 1);

        // Each ending command and quitting stop it too.
        let warming = host.start_warming().expect("warming starts");
        host.stop_warming();
        assert_eq!(warming.join().expect("thread"), 0);
        for handled in [
            Handled::Exit,
            Handled::NewSession,
            Handled::Resume(None),
            Handled::SetModel("other".to_owned()),
            Handled::PickModel,
            Handled::Compact,
            Handled::Reload,
        ] {
            assert!(ends_warming(&handled));
        }
        assert!(!ends_warming(&Handled::Continue));
    }

    #[test]
    fn warming_is_off_by_default_and_for_other_dialects() {
        let (port, bodies, done) = warming_listener();
        let (mut host, mut history) = warming_host(port);
        host.permission_settings.cache_warming = Settings::default().cache_warming;
        *host.last_plan.lock().expect("plan") = None;
        prepare_next(&host, &mut history);
        assert!(host.last_plan.lock().expect("plan").is_none());
        assert!(host.start_warming().is_none());

        host.permission_settings.cache_warming = true;
        host.dialect = Box::new(rune_net::chat_completions::ChatCompletions);
        prepare_next(&host, &mut history);
        assert!(host.last_plan.lock().expect("plan").is_none());
        assert!(host.start_warming().is_none());

        host.dialect = Box::new(rune_net::anthropic::Anthropic);
        lock_value(&host.endpoint).offline = true;
        prepare_next(&host, &mut history);
        assert!(host.start_warming().is_none());

        std::thread::sleep(std::time::Duration::from_millis(200));
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(bodies.lock().expect("bodies").is_empty());
        assert!(host.helper_usage.drain().is_empty());
    }

    #[test]
    fn warming_cost_has_its_own_line() {
        let (port, _bodies, done) = warming_listener();
        let (host, _history) = warming_host(port);
        assert_eq!(
            render_cost(&host.info("p", "e")),
            "no requests have been made in this session yet"
        );
        let sent = host.start_warming().expect("warming starts").join();
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(sent.expect("thread"), 6);
        host.absorb_helper_usage();
        let rendered = render_cost(&host.info("p", "e"));
        assert!(
            rendered
                .starts_with("cost unknown this session (6 requests, 66 in, 42 out)\nhelpers\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("(cache warming)   6 req   in 66  cached 0 (0%)  out 42"),
            "{rendered}"
        );
    }

    #[test]
    fn helper_usage_appears_under_its_label_in_cost() {
        let host = test_host();
        host.charge(
            HelperKind::Main,
            "m",
            &rune_net::stream::Usage {
                input_tokens: Some(1_000),
                output_tokens: Some(100),
                ..rune_net::stream::Usage::default()
            },
            1,
        );
        let usage = |input, output| rune_net::stream::Usage {
            input_tokens: Some(input),
            output_tokens: Some(output),
            ..rune_net::stream::Usage::default()
        };
        host.helper_usage
            .record(HelperKind::PermissionReview, "small", usage(200, 10));
        host.helper_usage
            .record(HelperKind::PermissionReview, "small", usage(300, 20));
        host.helper_usage
            .record(HelperKind::Vision, "eyes", usage(1_500, 90));
        host.absorb_helper_usage();
        host.context_replaced(
            &rune_agent::compaction::CompactionReport {
                kind: rune_agent::compaction::CompactionKind::Checkpoint,
                pruned_results: 0,
                removed_turns: 1,
                remaining_turns: 1,
                usage: usage(2_000, 400),
            },
            None,
        );
        assert_eq!(
            render_cost(&host.info("p", "e")),
            "cost unknown this session (5 requests, 5.0k in, 620 out)\n  \
             m   1 req   in 1.0k  cached 0 (0%)  out 100  reasoning 0   cost unknown\n\
             helpers\n  \
             eyes (image analysis)   1 req   in 1.5k  cached 0 (0%)  out 90  reasoning 0   cost unknown\n  \
             small (permission review)   2 req   in 500  cached 0 (0%)  out 30  reasoning 0   cost unknown\n  \
             test (compaction)   1 req   in 2.0k  cached 0 (0%)  out 400  reasoning 0   cost unknown"
        );
        assert!(host.helper_usage.drain().is_empty());
    }

    #[test]
    fn a_priced_helper_adds_to_the_session_cost_and_shows_its_own() {
        let mut totals = Totals::default();
        let usage = rune_net::stream::Usage {
            input_tokens: Some(100),
            output_tokens: Some(10),
            ..rune_net::stream::Usage::default()
        };
        totals.record(Some("image analysis"), "p", "m", &usage, Some(1_500_000));
        totals.record(Some("image analysis"), "p", "m", &usage, Some(500_000));
        totals.record(Some("permission review"), "p", "m", &usage, None);
        let cost = totals.cost();
        assert_eq!((cost.known, cost.unpriced), (Some(2_000_000), 1));
        assert_eq!(totals.requests, 3);
        let rendered = render_cost(&test_info_with(totals));
        let dollars = rune_net::models_dev::dollars(2_000_000);
        assert!(
            rendered.starts_with(&format!(
                "spent at least ${dollars} this session (3 requests, 300 in, 30 out)\n\
                 no price is known for 1 of these requests\n"
            )),
            "{rendered}"
        );
        assert!(
            rendered.contains(&format!(
                "  m (image analysis)   2 req   in 200  cached 0 (0%)  out 20  reasoning 0   ${dollars}\n"
            )),
            "{rendered}"
        );
        assert!(
            rendered.ends_with(
                "  m (permission review)   1 req   in 100  cached 0 (0%)  out 10  reasoning 0   cost unknown"
            ),
            "{rendered}"
        );
    }

    fn parts(entries: &[(&'static str, u64)]) -> BTreeMap<&'static str, u64> {
        rune_agent::tokens::CONTEXT_PARTS
            .iter()
            .map(|key| (*key, 0))
            .chain(entries.iter().copied())
            .collect()
    }

    fn breakdown(
        entries: &[(&'static str, u64)],
        ceiling: Option<u64>,
    ) -> rune_agent::tokens::ContextBreakdown {
        let parts = parts(entries);
        let total = parts.values().sum();
        rune_agent::tokens::ContextBreakdown {
            total_tokens: total,
            anchored: true,
            ceiling_tokens: ceiling,
            free_tokens: ceiling.map(|ceiling: u64| ceiling.saturating_sub(total)),
            parts,
            tool_results: std::iter::once(("read_file".to_owned(), 300)).collect(),
        }
    }

    #[test]
    fn context_bar_cells_sum_to_the_width() {
        for width in [12_u16, 40, 80, 200] {
            let cells = usize::from(width.saturating_sub(2)).min(60);
            let shares = parts(&[
                ("base_prompt", 333),
                ("tool_schemas", 2_000),
                ("tool_results", 4_100),
            ]);
            let (drawn, free) = context_cells(&shares, 10_000, cells);
            let used: usize = drawn.iter().map(|(_, count)| *count).sum();
            assert_eq!(used + free, cells, "{width}");
        }
        // A request over the ceiling still fills the bar exactly.
        let (drawn, free) = context_cells(&parts(&[("tool_results", 30_000)]), 10_000, 40);
        assert_eq!(
            drawn.iter().map(|(_, count)| *count).sum::<usize>() + free,
            40
        );
    }

    #[test]
    fn small_parts_merge_into_other() {
        let shares = parts(&[("tool_results", 9_000), ("reasoning", 40)]);
        let (drawn, _) = context_cells(&shares, 10_000, 38);
        assert!(drawn.iter().all(|(letter, _)| *letter != 'r'), "{drawn:?}");
        assert!(drawn.iter().any(|(letter, _)| *letter == 't'), "{drawn:?}");
    }

    #[test]
    fn ansi16_bar_uses_letters() {
        let view = render_context(
            &breakdown(
                &[("tool_schemas", 2_000), ("tool_results", 4_000)],
                Some(10_000),
            ),
            40,
            &Theme::dark(),
            ColorDepth::Ansi16,
            false,
        );
        let mut grid = rune_term::Grid::new(80, 2).expect("grid");
        grid.feed(view[0].as_bytes()).expect("bar");
        let plain = grid.row_text(0);
        assert!(plain.contains("sss") && plain.contains("ttt"), "{plain}");
        assert!(!plain.contains('\u{2588}'), "{plain}");
        assert_eq!(plain.chars().count(), 38, "{plain}");
        assert!(
            view[1].starts_with("6.0k of 10.0k tokens (60%)"),
            "{}",
            view[1]
        );
        let tools = view
            .iter()
            .position(|row| row.contains("tool results"))
            .expect("row");
        assert!(
            view[tools + 1].trim_start().starts_with("read_file"),
            "{view:?}"
        );
        let unknown = render_context(
            &breakdown(&[("tool_results", 10)], None),
            40,
            &Theme::dark(),
            ColorDepth::Ansi16,
            false,
        );
        assert_eq!(unknown[0], "10 tokens, window size unknown");
    }

    #[test]
    fn the_status_row_never_shows_an_unknown_or_tiny_cost_as_nothing() {
        let host = test_host();
        let usage = rune_net::stream::Usage {
            input_tokens: Some(10),
            ..rune_net::stream::Usage::default()
        };
        let review = |cost| {
            lock_value(&host.totals).record(
                Some("permission review"),
                "p",
                "m",
                &usage,
                Some(cost),
            );
        };
        review(40);
        let tiny = host.status_line_in(200, None);
        assert!(tiny.contains("<$0.0001"), "{tiny}");
        // The answer has no price yet, so what the reviewer cost is only a part.
        host.record_child_usage("unpriced", &usage);
        let part = host.status_line_in(200, None);
        assert!(!part.contains('$'), "{part}");
        review(1_960);
        let part = host.status_line_in(200, None);
        assert!(part.contains("at least $0.0020"), "{part}");
    }

    #[test]
    fn cost_lists_each_model_and_helpers() {
        let mut totals = Totals::default();
        let usage = rune_net::stream::Usage {
            input_tokens: Some(1_000),
            output_tokens: Some(100),
            cache_read_tokens: Some(500),
            reasoning_tokens: Some(20),
            ..rune_net::stream::Usage::default()
        };
        for model in ["alpha", "beta"] {
            totals.record(None, "p", model, &usage, None);
        }
        totals.record(Some("permission review"), "p", "small", &usage, None);
        let rendered = render_cost(&test_info_with(totals));
        assert_eq!(
            rendered,
            "cost unknown this session (3 requests, 3.0k in, 300 out)\n  \
             alpha   1 req   in 1.0k  cached 500 (50%)  out 100  reasoning 20   cost unknown\n  \
             beta   1 req   in 1.0k  cached 500 (50%)  out 100  reasoning 20   cost unknown\n\
             helpers\n  \
             small (permission review)   1 req   in 1.0k  cached 500 (50%)  out 100  reasoning 20   cost unknown"
        );
    }

    #[test]
    fn budget_line_shows_what_is_left() {
        let mut totals = Totals::default();
        let usage = rune_net::stream::Usage {
            input_tokens: Some(10),
            ..rune_net::stream::Usage::default()
        };
        totals.record(None, "p", "alpha", &usage, Some(250_000));
        let mut info = test_info_with(totals);
        info.spend_limit = Some(1_000_000);
        let rendered = render_cost(&info);
        let (limit, left) = (
            rune_net::models_dev::dollars(1_000_000),
            rune_net::models_dev::dollars(750_000),
        );
        assert!(
            rendered.ends_with(&format!("budget ${limit}: ${left} left")),
            "{rendered}"
        );
    }

    #[test]
    fn new_usage_accumulates_onto_restored_cost_totals() {
        use rune_session::{SessionEvent, SessionStore};

        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = Paths {
            state_root: root.join("state"),
            config_root: root.join("config"),
            data_root: root.join("data"),
        };
        let id = "restorecost1".parse().expect("id");
        let store = SessionStore::create(&paths, &id).expect("session");
        for turn in 1_u64..=3 {
            store
                .append(SessionEvent::TurnStarted { turn })
                .expect("start");
            store
                .append(SessionEvent::UsageRecorded {
                    input_tokens: turn.saturating_mul(100),
                    output_tokens: turn.saturating_mul(10),
                })
                .expect("usage");
            store
                .append(SessionEvent::TurnFinished { turn })
                .expect("finish");
        }
        drop(store);
        let state = session_log::inspect(&paths, &id).expect("saved state");
        let host = test_host();
        *host.totals.lock().expect("totals") = Totals::from_saved(&state);
        host.charge(
            HelperKind::Main,
            "m",
            &rune_net::stream::Usage {
                input_tokens: Some(100),
                output_tokens: Some(10),
                ..rune_net::stream::Usage::default()
            },
            1,
        );
        assert_eq!(
            render_cost(&host.info("p", "e")),
            "cost unknown this session (4 requests, 700 in, 70 out)\n  \
             m   1 req   in 100  cached 0 (0%)  out 10  reasoning 0   cost unknown"
        );
    }

    #[test]
    fn usage_from_a_turn_is_added_to_the_session_total() {
        let host = test_host();
        host.charge(
            HelperKind::Main,
            "m",
            &rune_net::stream::Usage {
                input_tokens: Some(10),
                output_tokens: Some(4),
                ..rune_net::stream::Usage::default()
            },
            1,
        );
        host.charge(
            HelperKind::Main,
            "m",
            &rune_net::stream::Usage {
                input_tokens: Some(5),
                output_tokens: Some(1),
                cache_read_tokens: Some(3),
                ..rune_net::stream::Usage::default()
            },
            1,
        );
        let info = host.info("p", "e");
        assert_eq!(info.totals.requests, 2);
        assert_eq!(info.totals.input_tokens, 15);
        assert_eq!(info.totals.output_tokens, 5);
        assert_eq!(info.totals.cache_read_tokens, 3);
    }

    #[test]
    fn the_settings_command_reports_what_is_in_force() {
        let rendered = render_settings(&test_info());
        assert!(rendered.contains("permissions    auto"), "{rendered}");
        assert!(rendered.contains("context window 128.0k"), "{rendered}");
    }

    #[test]
    fn the_undo_command_is_recognized_rather_than_unknown() {
        let mut output = Vec::new();
        let action = handle_command(
            "undo",
            "",
            &empty_commands(),
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        assert_eq!(action, Handled::Undo);
    }

    #[test]
    fn undo_preview_arguments_dispatch_without_applying_undo() {
        for arguments in ["preview", "  preview  "] {
            let mut output = Vec::new();
            assert_eq!(
                handle_command(
                    "undo",
                    arguments,
                    &empty_commands(),
                    None,
                    Utf8Path::new("/w"),
                    &test_info(),
                    &mut output,
                )
                .expect("handled"),
                Handled::UndoPreview,
            );
            assert!(output.is_empty());
        }
    }

    #[test]
    fn undo_preview_shows_file_diffs_and_preserves_bytes_and_journals() {
        for accessible in [false, true] {
            let dir = tempfile::tempdir().expect("temp");
            let root = Utf8Path::from_path(dir.path()).expect("utf8");
            let paths = Paths {
                config_root: root.join("config"),
                state_root: root.join("state"),
                data_root: root.join("data"),
            };
            let id = SessionId::generate();
            let mut host = test_host();
            host.accessible = accessible;
            lock_value(&host.endpoint).offline = true;
            host.context = ExecutionContext::new(root.to_owned());
            host.fresh_turn_context();
            host.recorder = Some(Arc::new(Mutex::new(
                Recorder::create(&paths, &id).expect("recorder"),
            )));
            host.registry
                .insert(Box::new(rune_tools::WriteFile::new()))
                .expect("registered");
            let changed = root.join("changed.txt");
            let created = root.join("created.txt");
            std::fs::write(&changed, "original café\n").expect("fixture");
            for (path, content) in [
                (&changed, "intermediate\n"),
                (&changed, "latest 界"),
                (&created, "created\n"),
            ] {
                let output = host
                    .execute(
                        "write_file",
                        &serde_json::json!({"path": path, "content": content}),
                    )
                    .expect("write");
                assert!(!output.is_error, "{}", output.text);
            }
            let journal = host.undo.lock().expect("lock").clone();
            let events = host.events.lock().expect("lock").len();
            let log_path = paths
                .sessions_dir()
                .join(id.as_str())
                .join(rune_session::store::EVENTS_FILE);
            let log = std::fs::read(&log_path).expect("journal");
            let expected = host.preview_undo();
            let captured = Arc::new(Mutex::new(Vec::new()));
            let mut sink = LockedSink {
                stream: Arc::new(Mutex::new(SharedBuffer(Arc::clone(&captured)))),
            };
            for _ in 0..2 {
                let preview = host.preview_undo();
                assert_eq!(
                    preview, expected,
                    "preview consumed or changed undo records"
                );
                flush_lines(&host, &mut sink, &preview).expect("display preview");
            }
            let text = String::from_utf8(captured.lock().expect("lock").clone()).expect("utf8");
            for fragment in [
                "undo preview (files and mutation journal unchanged)",
                changed.as_str(),
                created.as_str(),
                "-latest 界",
                "+original café",
                "-created",
                "+++ /dev/null",
                "\\ No newline at end of file",
            ] {
                assert!(text.contains(fragment), "missing {fragment:?}: {text}");
            }
            assert!(!text.contains("intermediate"));
            assert_eq!(
                std::fs::read(&changed).expect("read"),
                "latest 界".as_bytes()
            );
            assert_eq!(std::fs::read(&created).expect("read"), b"created\n");
            assert_eq!(*host.undo.lock().expect("lock"), journal);
            assert_eq!(host.events.lock().expect("lock").len(), events);
            assert_eq!(std::fs::read(&log_path).expect("journal"), log);
            host.undo().expect("undo remains available");
            assert_eq!(
                std::fs::read(&changed).expect("read"),
                "original café\n".as_bytes()
            );
            assert!(!created.exists());
            assert!(!host.can_undo());
        }
    }

    #[test]
    fn undo_preview_of_a_rename_shows_restoration_and_removal_without_applying_them() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let mut host = test_host();
        host.context = ExecutionContext::new(root.to_owned());
        host.fresh_turn_context();
        host.registry
            .insert(Box::new(rune_tools::RenameFile))
            .expect("registered");
        let source = root.join("source");
        let destination = root.join("destination");
        std::fs::write(&source, "body\n").expect("fixture");
        assert!(
            !host
                .execute(
                    "rename_file",
                    &serde_json::json!({"path": "source", "new_path": "destination"}),
                )
                .expect("rename")
                .is_error
        );
        let journal = host.undo.lock().expect("lock").clone();
        let preview = host.preview_undo().join("\n");
        for fragment in [
            format!("would restore {source}\n--- /dev/null\n+++ {source}\n@@ -0,0 +1,1 @@\n+body"),
            format!(
                "would remove {destination}\n--- {destination}\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-body"
            ),
        ] {
            assert!(preview.contains(&fragment), "{preview}");
        }
        assert!(!source.exists());
        assert_eq!(std::fs::read(&destination).expect("read"), b"body\n");
        assert_eq!(*host.undo.lock().expect("lock"), journal);
        host.undo().expect("undo");
        assert_eq!(std::fs::read(&source).expect("read"), b"body\n");
        assert!(!destination.exists());
    }

    #[test]
    fn undo_preview_reports_read_errors_and_keeps_all_records() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let host = test_host();
        assert!(host.preview_undo()[0].contains("nothing to undo"));
        let unreadable = root.join("directory");
        let readable = root.join("readable");
        std::fs::write(&unreadable, "original").expect("fixture");
        host.remember(&unreadable);
        std::fs::remove_file(&unreadable).expect("remove");
        std::fs::create_dir(&unreadable).expect("directory");
        host.remember(&readable);
        std::fs::write(&readable, "body\n").expect("fixture");
        let journal = host.undo.lock().expect("lock").clone();
        let preview = host.preview_undo().join("\n");
        assert!(
            preview.contains(&format!("`{unreadable}` could not be previewed:")),
            "{preview}"
        );
        assert!(
            preview.contains(&format!("would remove {readable}")),
            "{preview}"
        );
        assert!(preview.contains("-body"), "{preview}");
        assert_eq!(*host.undo.lock().expect("lock"), journal);
        assert!(unreadable.is_dir());
        assert_eq!(std::fs::read(&readable).expect("read"), b"body\n");
    }

    #[test]
    fn undo_preview_refuses_large_files_without_consuming_records() {
        let dir = tempfile::tempdir().expect("temp");
        let path = Utf8Path::from_path(dir.path()).expect("utf8").join("large");
        let host = test_host();
        host.remember(&path);
        std::fs::File::create(&path)
            .expect("file")
            .set_len(rune_tools::mutation::MAX_WRITE_BYTES as u64 + 1)
            .expect("length");
        assert!(
            host.preview_undo()
                .join("\n")
                .contains("could not be previewed")
        );
        assert!(host.can_undo());
    }

    #[cfg(unix)]
    #[test]
    fn undo_preview_refuses_fifo() {
        let dir = tempfile::tempdir().expect("temp");
        let path = Utf8Path::from_path(dir.path()).expect("utf8").join("fifo");
        let host = test_host();
        host.remember(&path);
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&path)
                .status()
                .expect("mkfifo")
                .success()
        );
        assert!(host.preview_undo().join("\n").contains("regular file"));
        assert!(host.can_undo());
    }

    #[test]
    fn undo_diffs_cover_context_newlines_binary_empty_and_unchanged_files() {
        let path = Utf8Path::new("file");
        assert_eq!(
            undo_diff(path, Some(b"same\n"), Some(b"same\n")),
            ["no byte changes"]
        );
        assert_eq!(undo_diff(path, None, None), ["no byte changes"]);
        assert_eq!(
            undo_diff(path, Some(b""), None),
            ["--- file", "+++ /dev/null", "@@ -0,0 +0,0 @@"]
        );
        assert_eq!(
            undo_diff(path, None, Some(b"")),
            ["--- /dev/null", "+++ file", "@@ -0,0 +0,0 @@"]
        );
        assert_eq!(
            undo_diff(path, Some(b"line"), Some(b"line\n")),
            [
                "--- file",
                "+++ file",
                "@@ -1,1 +1,1 @@",
                "-line",
                "\\ No newline at end of file",
                "+line",
            ]
        );
        for bytes in [&b"\xff"[..], &b"\0"[..]] {
            assert_eq!(
                undo_diff(path, Some(bytes), Some(b"a")),
                [
                    "--- file",
                    "+++ file",
                    "binary contents differ (1 -> 1 bytes)",
                ]
            );
        }
        let old = b"1\n2\n3\n4\n5\ncurrent\n7\n8\n9\n10\n";
        let new = b"1\n2\n3\n4\n5\noriginal\n7\n8\n9\n10\n";
        assert_eq!(
            undo_diff(path, Some(old), Some(new)),
            [
                "--- file",
                "+++ file",
                "@@ -3,7 +3,7 @@",
                " 3",
                " 4",
                " 5",
                "-current",
                "+original",
                " 7",
                " 8",
                " 9",
            ]
        );
    }

    #[test]
    fn a_bare_rename_asks_for_a_title() {
        // A rename with no title would set the session title to nothing, which
        // is not something the user can undo from the interface.
        let mut output = Vec::new();
        let action = handle_command(
            "rename",
            "  ",
            &empty_commands(),
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        assert_eq!(action, Handled::Continue);
        let text = String::from_utf8_lossy(&output);
        assert!(text.contains("/rename <title>"), "{text}");
    }

    #[test]
    fn resuming_takes_an_optional_session_id() {
        for (arguments, expected) in [
            ("", Handled::Resume(None)),
            ("  ", Handled::Resume(None)),
            (
                " AbCdEf123456 ",
                Handled::Resume(Some("AbCdEf123456".to_owned())),
            ),
        ] {
            let mut output = Vec::new();
            let action = handle_command(
                "resume",
                arguments,
                &empty_commands(),
                None,
                Utf8Path::new("/w"),
                &test_info(),
                &mut output,
            )
            .expect("handled");
            assert_eq!(action, expected, "{arguments:?}");
            assert!(output.is_empty());
        }
    }

    #[test]
    fn an_unknown_session_is_named_and_not_opened() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = Paths {
            state_root: root.join("state"),
            config_root: root.join("config"),
            data_root: root.join("data"),
        };
        for raw in ["AbCdEf123456", "not an id"] {
            let Err(message) = open_saved(&paths, raw) else {
                panic!("{raw} opened");
            };
            assert_eq!(message, format!("no session `{raw}`"));
        }
    }

    #[test]
    fn renaming_a_session_asks_for_a_new_title() {
        let mut output = Vec::new();
        let action = handle_command(
            "rename",
            "fix the parser",
            &empty_commands(),
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        assert_eq!(action, Handled::Rename("fix the parser".to_owned()));
    }

    #[test]
    fn only_the_two_file_rewriting_tools_are_treated_as_mutations() {
        // A shell command changes something, but what it changed cannot be read
        // off its arguments, so offering an undo for it would be a lie.
        let write = serde_json::json!({ "path": "a.txt", "content": "x" });
        assert_eq!(
            mutating_path("write_file", &write).map(Utf8Path::to_owned),
            Some(Utf8PathBuf::from("a.txt"))
        );
        assert_eq!(
            mutating_path("edit_file", &write).map(Utf8Path::to_owned),
            Some(Utf8PathBuf::from("a.txt"))
        );
        assert_eq!(mutating_path("shell", &write), None);
        assert_eq!(mutating_path("read_file", &write), None);
        // A call missing its path is not a mutation this can track.
        assert_eq!(mutating_path("write_file", &serde_json::json!({})), None);
    }

    #[test]
    fn undoing_a_creation_removes_the_file() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let host = test_host();
        let created = root.join("made.txt");

        // Captured before the file exists, which is what the tool boundary does
        // on the call that creates it.
        host.remember(&created);
        std::fs::write(&created, "created by the session").expect("write");
        host.undo().expect("undo");
        assert!(!created.exists(), "the created file was left behind");
    }

    #[test]
    fn oversized_rename_snapshot_refuses_mutation_and_undo_records() {
        let dir = tempfile::tempdir().expect("workspace");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let mut host = test_host();
        host.context = ExecutionContext::new(root.to_owned());
        host.fresh_turn_context();
        host.registry
            .insert(Box::new(rune_tools::RenameFile))
            .expect("tool");
        let source = root.join("source");
        let file = std::fs::File::create(&source).expect("source");
        file.set_len(rune_tools::mutation::MAX_WRITE_BYTES as u64 + 1)
            .expect("size");
        let output = host
            .execute(
                "rename_file",
                &serde_json::json!({"path":"source","new_path":"destination"}),
            )
            .expect("result");
        assert!(output.is_error);
        assert!(source.exists());
        assert!(!root.join("destination").exists());
        assert!(!host.can_undo());
    }

    #[cfg(unix)]
    #[test]
    fn fifo_rename_snapshot_is_refused_without_opening_it() {
        let dir = tempfile::tempdir().expect("workspace");
        let path = dir.path().join("fifo");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&path)
                .status()
                .expect("mkfifo")
                .success()
        );
        assert_eq!(
            rename_snapshot(Utf8Path::from_path(&path).expect("utf8"))
                .expect_err("regular files only")
                .code(),
            ErrorCode::UnsafePath
        );
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_rename_source_is_not_recorded_as_absent() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("workspace");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let source = root.join("source");
        std::fs::write(&source, "only copy").expect("source");
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o000))
            .expect("permissions");
        // Privileged test runners can still read mode-000 files.
        if std::fs::File::open(&source).is_ok() {
            return;
        }
        let mut host = test_host();
        host.context = ExecutionContext::new(root.to_owned());
        host.fresh_turn_context();
        host.registry
            .insert(Box::new(rune_tools::RenameFile))
            .expect("tool");
        let output = host
            .execute(
                "rename_file",
                &serde_json::json!({"path":"source","new_path":"destination"}),
            )
            .expect("result");
        assert!(output.is_error);
        assert!(source.exists());
        assert!(!root.join("destination").exists());
        assert!(!host.can_undo());
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600))
            .expect("permissions");
        assert_eq!(std::fs::read(&source).expect("retained"), b"only copy");
    }

    #[test]
    fn undoing_a_file_rename_restores_the_source_and_removes_the_destination() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let mut host = test_host();
        host.context = ExecutionContext::new(root.to_owned());
        host.fresh_turn_context();
        host.registry
            .insert(Box::new(rune_tools::RenameFile))
            .expect("registered");
        std::fs::write(root.join("source"), [0, 255, 10]).expect("fixture");
        let output = host
            .execute(
                "rename_file",
                &serde_json::json!({"path": "source", "new_path": "destination"}),
            )
            .expect("rename");
        assert!(!output.is_error);
        assert!(!root.join("source").exists());
        assert!(root.join("destination").exists());
        host.undo().expect("undo");
        assert_eq!(
            std::fs::read(root.join("source")).expect("read"),
            [0, 255, 10]
        );
        assert!(!root.join("destination").exists());
    }

    #[test]
    fn a_refused_file_rename_does_not_create_an_undo_record() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let mut host = test_host();
        host.context = ExecutionContext::new(root.to_owned());
        host.fresh_turn_context();
        host.registry
            .insert(Box::new(rune_tools::RenameFile))
            .expect("registered");
        std::fs::create_dir(root.join("directory")).expect("fixture");
        let output = host
            .execute(
                "rename_file",
                &serde_json::json!({"path": "directory", "new_path": "destination"}),
            )
            .expect("tool error");
        assert!(output.is_error);
        assert!(!host.can_undo());
        assert!(root.join("directory").is_dir());
    }

    /// A host whose workspace is a git repository with checkpoints on.
    /// None when git is not installed.
    #[cfg(unix)]
    fn checkpointed_host() -> Option<(tempfile::TempDir, Utf8PathBuf, SessionHost)> {
        let present = std::process::Command::new("git")
            .args(["--version"])
            .output()
            .is_ok_and(|output| output.status.success());
        if !present {
            eprintln!("skipped: git is not installed");
            return None;
        }
        let root = tempfile::tempdir().expect("tempdir");
        let base = Utf8PathBuf::from_path_buf(root.path().canonicalize().expect("canonical"))
            .expect("utf8");
        let workspace = base.join("work");
        std::fs::create_dir(&workspace).expect("workspace");
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&workspace)
            .status()
            .expect("git init");
        assert!(init.success());
        std::fs::write(workspace.join("a.txt"), "first\n").expect("file");
        let paths = Paths {
            config_root: base.join("config"),
            state_root: base.join("state"),
            data_root: base.join("data"),
        };
        let shadow = crate::checkpoint::Shadow::open(&paths, &workspace)
            .expect("open")
            .expect("shadow");
        let record: crate::checkpoint::Record = Arc::new(|_| Ok(()));
        let notify: crate::checkpoint::Notify = Arc::new(|line| panic!("unexpected: {line}"));
        let mut host = test_host();
        host.checkpoints = Some(crate::checkpoint::Checkpoints::start(
            shadow,
            "session".to_owned(),
            record,
            notify,
        ));
        Some((root, workspace, host))
    }

    /// Runs one turn whose work is `change`, with both boundary snapshots.
    #[cfg(unix)]
    fn checkpointed_turn(host: &SessionHost, turn: u64, change: impl FnOnce()) {
        let checkpoints = host.checkpoints.as_ref().expect("checkpoints");
        checkpoints.turn_started(turn);
        assert!(checkpoints.wait_for_start(std::time::Duration::from_secs(30)));
        change();
        checkpoints.turn_finished(turn);
        assert!(checkpoints.wait_idle(std::time::Duration::from_secs(30)));
    }

    #[cfg(unix)]
    #[test]
    fn undo_reports_outside_changes_and_writes_nothing() {
        let Some((_root, workspace, host)) = checkpointed_host() else {
            return;
        };
        let file = workspace.join("a.txt");
        checkpointed_turn(&host, 1, || {
            std::fs::write(&file, "from the turn\n").expect("edit");
        });
        std::fs::write(&file, "from another editor\n").expect("edit");

        let lines = host
            .checkpoint_restore(RestoreAsk::Undo, false)
            .expect("lines");
        assert_eq!(
            lines,
            vec![
                "these files changed outside this session since the last checkpoint:".to_owned(),
                "M a.txt +1 -1".to_owned(),
                "run /undo confirm to restore anyway (a snapshot of the current state is kept, so /redo brings it back)".to_owned(),
            ]
        );
        assert_eq!(
            std::fs::read_to_string(&file).expect("read"),
            "from another editor\n"
        );
        assert!(host.take_updates().is_empty());

        let lines = host
            .checkpoint_restore(RestoreAsk::UndoConfirm, false)
            .expect("lines");
        assert_eq!(lines[0], "restored the workspace to before turn 1");
        assert_eq!(std::fs::read_to_string(&file).expect("read"), "first\n");
        let lines = host
            .checkpoint_restore(RestoreAsk::Redo, false)
            .expect("lines");
        assert_eq!(lines[0], "restored the workspace to after turn 1");
        assert_eq!(
            std::fs::read_to_string(&file).expect("read"),
            "from another editor\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn undo_then_redo_round_trips() {
        let Some((_root, workspace, host)) = checkpointed_host() else {
            return;
        };
        let made = workspace.join("made-by-command");
        let bytes = b"\x00binary\xffcontent".to_vec();
        checkpointed_turn(&host, 1, || {
            std::fs::write(&made, &bytes).expect("create");
        });
        checkpointed_turn(&host, 2, || {});

        let preview = host
            .checkpoint_restore(RestoreAsk::Undo, true)
            .expect("lines");
        assert_eq!(
            preview,
            vec![
                "undo preview: going back to before turn 1 would".to_owned(),
                "delete made-by-command".to_owned(),
            ]
        );
        assert!(made.exists(), "a preview changes nothing");
        let undone = host
            .checkpoint_restore(RestoreAsk::Undo, false)
            .expect("lines");
        assert_eq!(
            undone,
            vec![
                "restored the workspace to before turn 1".to_owned(),
                "deleted made-by-command".to_owned()
            ]
        );
        assert!(!made.exists());
        let again = host
            .checkpoint_restore(RestoreAsk::Undo, false)
            .expect("lines");
        assert_eq!(
            again,
            vec!["nothing to undo: no turn in this session changed files".to_owned()]
        );
        let redone = host
            .checkpoint_restore(RestoreAsk::Redo, false)
            .expect("lines");
        assert_eq!(
            redone,
            vec![
                "restored the workspace to after turn 1".to_owned(),
                "A made-by-command".to_owned()
            ]
        );
        assert_eq!(std::fs::read(&made).expect("read"), bytes);
        let none = host
            .checkpoint_restore(RestoreAsk::Redo, false)
            .expect("lines");
        assert_eq!(none, vec!["nothing to redo".to_owned()]);
    }

    #[cfg(unix)]
    #[test]
    fn restore_pushes_a_context_update() {
        let Some((_root, workspace, host)) = checkpointed_host() else {
            return;
        };
        let file = workspace.join("a.txt");
        checkpointed_turn(&host, 1, || {
            std::fs::write(&file, "one\n").expect("edit");
        });
        checkpointed_turn(&host, 2, || {
            std::fs::write(&file, "two\n").expect("edit");
        });
        let message = |turn| session_log::UserMessage {
            index: 0,
            text: "edit".to_owned(),
            turn,
        };
        assert_eq!(rewind_files(&host, &message(Some(1))), Ok(1));
        assert!(rewind_files(&host, &message(None)).is_err());

        host.checkpoint_restore(RestoreAsk::Undo, true)
            .expect("lines");
        assert!(
            host.take_updates().is_empty(),
            "a preview tells the model nothing"
        );
        host.checkpoint_restore(RestoreAsk::Undo, false)
            .expect("lines");
        assert_eq!(
            host.take_updates(),
            vec!["Files were restored to their state before turn 2.".to_owned()]
        );
        host.checkpoint_restore(RestoreAsk::Redo, false)
            .expect("lines");
        assert_eq!(
            host.take_updates(),
            vec!["Files were restored to their state after turn 2.".to_owned()]
        );
        let preview = host.restore_before_turn(1, true, false).expect("preview");
        assert!(
            matches!(&preview, crate::checkpoint::RestoreReport::Done(changes) if changes.len() == 1)
        );
        assert_eq!(std::fs::read_to_string(&file).expect("read"), "two\n");
        host.restore_before_turn(1, false, false).expect("restore");
        assert_eq!(std::fs::read_to_string(&file).expect("read"), "first\n");
        assert_eq!(
            host.take_updates(),
            vec!["Files were restored to their state before turn 1.".to_owned()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn checkpoints_off_create_no_store() {
        let present = std::process::Command::new("git")
            .args(["--version"])
            .output()
            .is_ok_and(|output| output.status.success());
        if !present {
            eprintln!("skipped: git is not installed");
            return;
        }
        let root = tempfile::tempdir().expect("tempdir");
        let base = Utf8PathBuf::from_path_buf(root.path().canonicalize().expect("canonical"))
            .expect("utf8");
        let workspace = base.join("work");
        std::fs::create_dir(&workspace).expect("workspace");
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&workspace)
            .status()
            .expect("git init");
        assert!(init.success());
        let paths = Paths {
            config_root: base.join("config"),
            state_root: base.join("state"),
            data_root: base.join("data"),
        };
        let id = SessionId::generate();
        let recorder = Arc::new(Mutex::new(Recorder::create(&paths, &id).expect("create")));
        let notices = Arc::new(Mutex::new(Vec::new()));
        let store = paths.state_root.join("checkpoints");
        let off = start_checkpoints(&paths, &workspace, false, id.as_str(), &recorder, &notices);
        assert!(off.0.is_none() && !off.1);
        assert!(!store.exists());
        let on = start_checkpoints(&paths, &workspace, true, id.as_str(), &recorder, &notices);
        assert!(on.0.is_some() && !on.1);
        assert!(store.exists());
        assert!(notices.lock().expect("notices").is_empty());
    }

    #[test]
    fn undoing_a_change_restores_the_original_bytes() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let host = test_host();
        let changed = root.join("kept.txt");
        std::fs::write(&changed, "original\n").expect("write");

        host.remember(&changed);
        std::fs::write(&changed, "replaced\n").expect("write");
        host.undo().expect("undo");
        assert_eq!(
            std::fs::read_to_string(&changed).expect("read"),
            "original\n"
        );
    }

    #[test]
    fn preimages_survive_a_restart() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let store = root.join("session").join("preimages");
        let kept = root.join("kept.txt");
        let created = root.join("created.txt");
        let lost = root.join("lost.txt");
        std::fs::write(&kept, "original\n").expect("write");
        std::fs::write(&lost, "gone\n").expect("write");

        let mut first = test_host();
        first.preimage_dir = Mutex::new(Some(store.clone()));
        first.remember(&kept);
        first.remember(&created);
        first.remember(&lost);
        std::fs::write(&kept, "replaced\n").expect("write");
        std::fs::write(&created, "new\n").expect("write");
        std::fs::remove_file(store.join("3.bin")).expect("remove");
        drop(first);

        // A later session reads the records back; the first one per path wins
        // and a record whose bytes are gone is reported rather than guessed.
        let loaded = load_preimages(&store);
        assert_eq!(loaded.count, 3);
        assert_eq!(
            loaded.notices,
            vec![format!("undo record for {lost} is missing")]
        );
        let mut second = test_host();
        second.preimage_dir = Mutex::new(Some(store.clone()));
        second.preimage_count = std::sync::atomic::AtomicUsize::new(loaded.count);
        second.undo = Mutex::new(loaded.undo);
        second.remember(&kept);
        second.undo().expect("undo");
        assert_eq!(std::fs::read_to_string(&kept).expect("read"), "original\n");
        assert!(!created.exists());
        assert!(!store.exists(), "a finished undo removes the saved records");
    }

    #[test]
    fn the_no_repository_notice_is_shown_once() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let with_repository = test_host();
        assert!(!with_repository.note_command_without_repository());

        let mut host = test_host();
        host.preimage_dir = Mutex::new(Some(root.join("preimages")));
        assert!(host.note_command_without_repository());
        assert!(!host.note_command_without_repository());
    }

    #[test]
    fn the_first_state_of_a_file_is_what_undo_returns_to() {
        // A chain of edits must come back to where the session found the file,
        // not to the middle of the chain.
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let host = test_host();
        let path = root.join("chain.txt");
        std::fs::write(&path, "one\n").expect("write");

        host.remember(&path);
        std::fs::write(&path, "two\n").expect("write");
        host.remember(&path);
        std::fs::write(&path, "three\n").expect("write");
        host.undo().expect("undo");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "one\n");
    }

    #[test]
    fn undoing_twice_reports_nothing_left_rather_than_doing_it_again() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let host = test_host();
        let path = root.join("once.txt");
        assert!(!host.can_undo());
        std::fs::write(&path, "body\n").expect("write");
        host.remember(&path);
        assert!(host.can_undo());
        host.undo().expect("undo");
        assert!(!host.can_undo());
    }

    #[test]
    fn compaction_preview_matches_the_applied_plan_and_preserves_history() {
        let (host, mut history, _) = compaction_fixture();
        lock_value(&host.endpoint).offline = true;
        let before = serde_json::to_value(&history).expect("history");
        let plan = rune_agent::compaction::plan(&history, &host.limits).expect("plan");
        let captured = Arc::new(Mutex::new(Vec::new()));
        let mut sink = LockedSink {
            stream: Arc::new(Mutex::new(SharedBuffer(Arc::clone(&captured)))),
        };
        preview_compaction(&host, &history, &mut sink).expect("preview");
        let text = String::from_utf8(captured.lock().expect("lock").clone()).expect("utf8");
        for line in [
            "compaction preview (history unchanged)",
            "8 record(s) would be summarized",
            "1 record(s) retained verbatim",
        ] {
            assert!(text.contains(line), "{text}");
        }
        assert_eq!(serde_json::to_value(&history).expect("history"), before);
        assert!(host.events.lock().expect("events").is_empty());
        let retained = history.turns()[plan.removed_turns..].to_vec();
        let removed = rune_agent::compaction::apply(&mut history, &plan, "test summary");
        // Only the newest prompt is kept: four exchanges are summarized.
        assert_eq!(removed, 8);
        assert_eq!(history.len(), 1 + 1);
        // Applying renumbers sequence positions, but retains content verbatim.
        for (after, before) in history.turns()[1..].iter().zip(retained) {
            assert_eq!(after.role, before.role);
            assert_eq!(after.parts, before.parts);
            assert_eq!(after.replay, before.replay);
        }
    }

    #[test]
    fn compact_preview_arguments_dispatch_without_starting_compaction() {
        for (arguments, expected) in [
            ("preview", Handled::CompactPreview),
            ("  preview  ", Handled::CompactPreview),
            ("", Handled::Compact),
        ] {
            let mut output = Vec::new();
            assert_eq!(
                handle_command(
                    "compact",
                    arguments,
                    &empty_commands(),
                    None,
                    Utf8Path::new("/w"),
                    &test_info(),
                    &mut output,
                )
                .expect("handled"),
                expected,
            );
        }
    }

    #[test]
    fn compacting_a_short_conversation_says_so_rather_than_failing() {
        let host = test_host();
        let mut history = History::new();
        history.push_user("hello");
        let captured: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let mut sink = LockedSink {
            stream: Arc::new(Mutex::new(SharedBuffer(Arc::clone(&captured)))),
        };
        compact_history(
            &host,
            &mut history,
            &mut sink,
            &mut rune_term::input::KeyReader::line_mode(),
            &mut rune_term::shell::EscapeGesture::default(),
            None,
        )
        .expect("compacted");
        let text = String::from_utf8(captured.lock().expect("lock").clone()).expect("utf8");
        assert!(text.contains("nothing to compact"), "{text}");
        assert_eq!(history.len(), 1, "the conversation was changed anyway");
    }

    /// A summarizer reply in the checkpoint shape.
    const CHECKPOINT_REPLY: &str = "## Goal\n- finish the fixture task\n## Constraints\n- none\n## Decisions\n- none\n## State\n### Done\n- the earlier fixture exchanges established the task and its progress\n### In progress\n- none\n### Blocked\n- none\n## Next steps\n- continue using the retained conversation\n## Files that matter\n- none\n## Facts to keep\n- none";

    #[test]
    fn failed_manual_archive_keeps_history_and_previous_records() {
        let (mut host, mut history, _) = compaction_fixture();
        let temp = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(temp.path()).expect("utf8");
        let paths = Paths {
            state_root: root.join("state"),
            config_root: root.join("config"),
            data_root: root.join("data"),
        };
        let id = "archivefail1".parse().expect("id");
        let recorder = Recorder::create(&paths, &id).expect("recorder");
        let archive = paths.session_dir(&id).join("compaction-archive.json");
        rune_core::paths::write_private(&archive, "broken archive").expect("fixture");
        host.recorder = Some(Arc::new(Mutex::new(recorder)));
        let before = history.clone();
        let plan = rune_agent::compaction::plan(&history, &host.limits).expect("plan");
        let fetch = SummaryFixture::new(CHECKPOINT_REPLY);
        let error = compact_session(&host, &mut history, &plan, &fetch, true)
            .expect_err("archive failure must prevent replacement");
        assert_eq!(error.code(), ErrorCode::CorruptRecord);
        assert!(error.message().contains("history unchanged"));
        assert_eq!(history.turns(), before.turns());
        assert_eq!(
            std::fs::read_to_string(archive).expect("old archive"),
            "broken archive"
        );
        assert_eq!(
            *host.transcript.lock().expect("transcript"),
            history_entries(before.turns())
        );
    }

    #[test]
    fn pin_dispatch_preserves_exact_arguments_and_supports_listing() {
        for arguments in ["", "  Keep café and 日本語.\nNever commit.  "] {
            let mut output = Vec::new();
            assert_eq!(
                handle_command(
                    "pin",
                    arguments,
                    &empty_commands(),
                    None,
                    Utf8Path::new("/w"),
                    &test_info(),
                    &mut output,
                )
                .expect("dispatch"),
                Handled::Pin((!arguments.is_empty()).then(|| arguments.to_owned()))
            );
        }
        assert!(rune_term::commands::find("pin").is_some());
    }

    #[test]
    fn automatic_compaction_keeps_three_exact_pins_in_every_following_provider_request() {
        let constraints = [
            "Never commit.",
            "Preserve café and 日本語.\nKeep whitespace.",
            "  No new dependencies.  ",
        ];
        let (host, mut history, mut plan) = compaction_fixture();
        for constraint in constraints {
            history.pin_constraint(constraint).expect("pin");
        }
        let mut fetch = SummaryFixture::new(CHECKPOINT_REPLY);
        fetch.events = Some(Arc::clone(&host.events));
        for round in 0..3 {
            if round > 0 {
                for index in 0..4 {
                    history.push_user(format!("round {round} question {index}"));
                    history.push_assistant(vec![rune_net::message::ContentPart::Text {
                        text: "earlier answer ".repeat(100),
                    }]);
                }
                history.push_user("continue the fixture");
            }
            plan.messages = history.to_messages();
            let before = fetch.requests.lock().expect("requests").len();
            host.prepare_request(&mut history, &mut plan, &fetch)
                .expect("automatic compaction");
            assert_eq!(fetch.requests.lock().expect("requests").len(), before + 1);
            for constraint in constraints {
                let requests = fetch.requests.lock().expect("requests");
                let messages = requests.last().expect("summary request")["messages"]
                    .as_array()
                    .expect("summary messages");
                assert!(messages.iter().any(|message| {
                    message["role"] == "user"
                        && message["content"]
                            .as_str()
                            .is_some_and(|text| text.contains(constraint))
                }));
            }
            assert_eq!(history.pinned_constraints(), constraints);
            rune_net::transport::stream_completion(
                &fetch,
                &lock_value(&host.endpoint),
                host.dialect.as_ref(),
                &plan,
                rune_net::transport::RequestTimeouts::from_settings(&host.limits, None),
                &|| false,
            )
            .expect("following provider request");
            let requests = fetch.requests.lock().expect("requests");
            let messages = requests.last().expect("following request")["messages"]
                .as_array()
                .expect("messages");
            let user_text: Vec<&str> = messages
                .iter()
                .filter(|message| message["role"] == "user")
                .filter_map(|message| message["content"].as_str())
                .collect();
            for constraint in constraints {
                assert!(
                    user_text.iter().any(|text| text.contains(constraint)),
                    "missing exact pin: {constraint}"
                );
            }
        }
    }

    #[test]
    fn pins_that_exceed_retained_capacity_block_compaction_without_dropping_constraints() {
        let (host, mut history, mut plan) = compaction_fixture();
        history
            .pin_constraint("exact pinned text ".repeat(2_000))
            .expect("pin");
        plan.messages = history.to_messages();
        let before = history.to_messages();
        let fetch =
            SummaryFixture::new("An unused summary because the pins cannot fit in the window.");
        assert_eq!(
            host.prepare_request(&mut history, &mut plan, &fetch)
                .expect_err("pins exceed capacity")
                .code(),
            ErrorCode::TooLarge
        );
        assert!(fetch.requests.lock().expect("requests").is_empty());
        assert_eq!(history.to_messages(), before);
        assert_eq!(plan.messages, before);
    }

    #[test]
    fn crossing_the_configured_trigger_compacts_before_the_next_request() {
        let (host, mut history, mut plan) = compaction_fixture();
        let mut fetch = SummaryFixture::new(CHECKPOINT_REPLY);
        fetch.events = Some(Arc::clone(&host.events));
        let before = history.clone();
        let cut = rune_agent::compaction::plan(&history, &host.limits)
            .expect("plan")
            .removed_turns;
        let estimate = request_estimate(&host, &plan, None).expect("estimate");
        assert!(estimate.used_percent() >= 50 && estimate.used_percent() < 80);
        host.prepare_request(&mut history, &mut plan, &fetch)
            .expect("automatic compaction");
        assert_eq!(fetch.requests.lock().expect("requests").len(), 1);
        assert!(
            fetch.requests.lock().expect("requests")[0]
                .to_string()
                .contains("<transcript>")
        );
        assert_eq!(plan.messages, history.to_messages());
        assert!(
            history.turns()[0]
                .text()
                .contains("<conversation-checkpoint>")
        );
        for (retained, original) in history.turns()[1..].iter().zip(&before.turns()[cut..]) {
            assert_eq!(retained.parts, original.parts);
        }
        assert!(matches!(
            host.events.lock().expect("events").last(),
            Some(Event::ContextCompacted { .. })
        ));
        assert!(
            request_estimate(&host, &plan, None)
                .expect("estimate")
                .used_percent()
                < 50
        );
        host.capture_history(&history);
        assert_eq!(
            *host.transcript.lock().expect("transcript"),
            history_entries(before.turns()),
            "compaction must preserve the visible transcript without inserting the handoff"
        );
        history.validate().expect("compacted history is valid");
        rune_net::transport::stream_completion(
            &fetch,
            &lock_value(&host.endpoint),
            host.dialect.as_ref(),
            &plan,
            rune_net::transport::RequestTimeouts::from_settings(&host.limits, None),
            &|| false,
        )
        .expect("next model request");
        assert_eq!(fetch.requests.lock().expect("requests").len(), 2);
    }

    #[test]
    fn an_oversized_removable_prefix_compacts_with_a_small_retained_tail() {
        let (host, _, mut plan) = compaction_fixture();
        let mut history = History::new();
        history.push_user("earlier task");
        history.push_assistant(vec![rune_net::message::ContentPart::Text {
            text: "old answer ".repeat(10_000),
        }]);
        for index in 0..4 {
            history.push_user(format!("recent question {index}"));
            history.push_assistant(vec![rune_net::message::ContentPart::Text {
                text: "recent answer".to_owned(),
            }]);
        }
        history.push_user("continue the fixture");
        plan.messages = history.to_messages();
        plan.instructions = "preserve the current task".to_owned();
        plan.tools = inventory::advertisement(&host.registry);
        plan.max_output_tokens = Some(128);
        host.context_limit
            .store(10_000, std::sync::atomic::Ordering::Relaxed);
        let estimate = request_estimate(&host, &plan, None).expect("estimate");
        assert!(estimate.input_tokens > estimate.capacity);
        let cut = rune_agent::compaction::plan(&history, &host.limits).expect("cut");
        let retained = history.to_messages()[cut.removed_turns..].to_vec();
        let fetch = SummaryFixture::new(CHECKPOINT_REPLY);

        host.prepare_request(&mut history, &mut plan, &fetch)
            .expect("the removable prefix can be compacted");

        assert_eq!(fetch.requests.lock().expect("requests").len(), 1);
        assert_eq!(&history.to_messages()[1..], retained);
        assert_eq!(plan.messages, history.to_messages());
        assert!(
            request_estimate(&host, &plan, None)
                .expect("estimate")
                .input_tokens
                <= estimate.capacity
        );
        assert!(matches!(
            host.events.lock().expect("events").last(),
            Some(Event::ContextCompacted { .. })
        ));
        history.validate().expect("valid retained tail");
    }

    #[test]
    fn a_session_adopts_the_window_ollama_loaded_before_it_sends_anything() {
        use rune_testkit::routes::{Reply, RouteServer};
        let server = RouteServer::start(|asked| {
            Reply::json(&if asked.path == "/api/ps" {
                serde_json::json!({"models":[{"name":"m:latest","context_length":4096}]})
            } else {
                serde_json::json!({"done": true})
            })
        });
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let (mut host, mut history, mut plan) = compaction_fixture();
        host.usage_paths = Some(Paths::resolve(
            Some(root.as_str()),
            None,
            None,
            None,
            Some(root.as_str()),
        ));
        host.permission_settings.provider = rune_core::config::parse_provider("ollama");
        *lock_value(&host.endpoint) =
            Endpoint::anonymous(format!("{}/v1", server.address())).expect("endpoint");
        *host.model.lock().expect("model") = "m".to_owned();
        plan.model = "m".to_owned();
        plan.instructions = "stay on the task ".repeat(2_000);

        let err = host
            .prepare_request(
                &mut history,
                &mut plan,
                &rune_net::transport::UreqFetch::new(),
            )
            .expect_err("a request the server would cut");
        assert!(err.message().contains("4096-token window Ollama"), "{err}");
        assert_eq!(host.context_window(), Some(4096));
        assert_eq!(server.lines(), ["POST /api/chat", "GET /api/ps"]);
    }

    #[test]
    fn oversized_retained_requests_are_refused_before_summarizing() {
        for overhead in ["tail", "instructions", "tools"] {
            let (host, mut history, mut plan) = compaction_fixture();
            plan.max_output_tokens = Some(128);
            let cut = rune_agent::compaction::plan(&history, &host.limits).expect("cut");
            let mut retained_plan = plan.clone();
            retained_plan.messages.drain(..cut.removed_turns);
            let tail_tokens = request_estimate(&host, &retained_plan, None)
                .expect("tail estimate")
                .input_tokens;
            match overhead {
                "instructions" => plan.instructions = "instructions ".repeat(1000),
                "tools" => plan.tools = inventory::advertisement(&host.registry),
                _ => {}
            }
            retained_plan.instructions.clone_from(&plan.instructions);
            retained_plan.tools.clone_from(&plan.tools);
            let retained_tokens = request_estimate(&host, &retained_plan, None)
                .expect("retained request estimate")
                .input_tokens;
            if overhead != "tail" {
                assert!(retained_tokens > tail_tokens);
            }
            host.context_limit.store(
                retained_tokens - 1 + 128,
                std::sync::atomic::Ordering::Relaxed,
            );
            let before = history.to_messages();
            let fetch = SummaryFixture::new("unused");

            let error = host
                .prepare_request(&mut history, &mut plan, &fetch)
                .expect_err("retained request cannot fit");

            assert_eq!(error.code(), ErrorCode::TooLarge, "{overhead}");
            assert!(fetch.requests.lock().expect("requests").is_empty());
            assert_eq!(history.to_messages(), before);
            assert_eq!(plan.messages, before);
            assert!(host.events.lock().expect("events").is_empty());
        }
    }

    #[test]
    fn an_oversized_short_history_without_a_removable_prefix_is_refused() {
        let (host, _, mut plan) = compaction_fixture();
        let mut history = History::new();
        history.push_user("large prompt ".repeat(1000));
        plan.messages = history.to_messages();
        host.context_limit
            .store(1000, std::sync::atomic::Ordering::Relaxed);
        assert!(rune_agent::compaction::plan(&history, &host.limits).is_none());
        let before = history.to_messages();
        let fetch = SummaryFixture::new("unused");

        let error = host
            .prepare_request(&mut history, &mut plan, &fetch)
            .expect_err("no prefix can be removed");

        assert_eq!(error.code(), ErrorCode::TooLarge);
        assert!(fetch.requests.lock().expect("requests").is_empty());
        assert_eq!(history.to_messages(), before);
        assert_eq!(plan.messages, before);
    }

    #[test]
    fn below_the_trigger_no_summary_request_is_sent() {
        let (host, mut history, mut plan) = compaction_fixture();
        host.context_limit
            .store(100_000, std::sync::atomic::Ordering::Relaxed);
        let fetch = SummaryFixture::new("unused");
        let before = history.to_messages();
        host.prepare_request(&mut history, &mut plan, &fetch)
            .expect("fits");
        assert!(fetch.requests.lock().expect("requests").is_empty());
        assert_eq!(history.to_messages(), before);
        assert!(host.events.lock().expect("events").is_empty());
    }

    #[test]
    fn failed_automatic_compaction_preserves_history_and_blocks_the_model_request() {
        for (reply, status) in [("", 200), ("too short", 200), ("provider error", 500)] {
            let (host, mut history, mut plan) = compaction_fixture();
            let mut fetch = SummaryFixture::new(reply);
            fetch.status = status;
            let before = history.to_messages();
            assert!(
                host.prepare_request(&mut history, &mut plan, &fetch)
                    .is_err()
            );
            assert_eq!(history.to_messages(), before);
            assert_eq!(plan.messages, before);
            assert!(host.events.lock().expect("events").is_empty());
        }
    }

    #[test]
    fn max_tokens_compaction_summary_preserves_history_with_an_incomplete_summary_error() {
        for automatic in [false, true] {
            let (host, mut history, mut request_plan) = compaction_fixture();
            let reply =
                "This summary was stopped halfway through its account of the work completed.";
            rune_agent::compaction::validate_summary(reply).expect("otherwise usable summary");
            let mut fetch = SummaryFixture::new(reply);
            fetch.finish_reason = "length";
            let before = history.clone();
            let error = if automatic {
                host.prepare_request(&mut history, &mut request_plan, &fetch)
                    .expect_err("automatic compaction must reject a truncated summary")
            } else {
                let plan = rune_agent::compaction::plan(&history, &host.limits).expect("plan");
                compact_session(&host, &mut history, &plan, &fetch, false)
                    .expect_err("the shared summarizer must reject a truncated summary")
            };
            assert_eq!(error.code(), ErrorCode::InvalidState);
            assert!(error.message().contains("incomplete summary"), "{error}");
            assert!(error.message().contains("token limit"), "{error}");
            assert!(error.message().contains("nothing was changed"), "{error}");
            assert_eq!(history.turns(), before.turns());
            assert_eq!(request_plan.messages, before.to_messages());
            // The cut reply is never kept; the nudge gets the same answer.
            assert_eq!(fetch.requests.lock().expect("requests").len(), 2);
            assert!(host.events.lock().expect("events").is_empty());
            assert_eq!(
                *host.transcript.lock().expect("transcript"),
                history_entries(before.turns()),
            );
        }
    }

    #[test]
    fn compaction_estimates_include_instructions_tools_and_dialect_output_reserve() {
        let mut host = test_host();
        host.dialect = Box::new(rune_net::anthropic::Anthropic);
        host.context_limit
            .store(20_000, std::sync::atomic::Ordering::Relaxed);
        let mut plan = rune_net::provider::RequestPlan::new(host.model());
        plan.messages = rune_net::transport::one_shot_messages("hello");
        let small = request_estimate(&host, &plan, None).expect("estimate");
        plan.instructions = "instructions ".repeat(100);
        plan.tools = inventory::advertisement(&host.registry);
        let full = request_estimate(&host, &plan, None).expect("estimate");
        assert!(full.input_tokens > small.input_tokens);
        assert_eq!(
            full.capacity,
            20_000 - rune_net::anthropic::DEFAULT_MAX_TOKENS
        );
        assert_eq!(
            full.output_tokens, 0,
            "output reserve is subtracted exactly once"
        );
    }

    #[test]
    fn compaction_during_a_turn_keeps_new_transcript_entries_and_partial_answers() {
        let (host, mut history, mut plan) = compaction_fixture();
        history.push_assistant(vec![rune_net::message::ContentPart::Text {
            text: "completed step".to_owned(),
        }]);
        history.push_user("steered correction");
        plan.messages = history.to_messages();
        let fetch = SummaryFixture::new(CHECKPOINT_REPLY);
        host.prepare_request(&mut history, &mut plan, &fetch)
            .expect("compacted");
        let start = host
            .transcript_history_len
            .load(std::sync::atomic::Ordering::Relaxed);
        retain_partial_answer(&mut history, start, "partial next step");
        host.capture_history(&history);
        let entries = host.transcript.lock().expect("transcript");
        for text in ["completed step", "steered correction", "partial next step"] {
            assert_eq!(entries.iter().filter(|entry| entry.text == text).count(), 1);
        }
    }

    #[test]
    fn the_last_reply_is_read_from_the_conversation_not_the_screen() {
        let mut history = History::new();
        history.push_user("do a thing");
        assert_eq!(last_reply(&history), None, "a user turn is not a reply");
        history.push_assistant(vec![rune_net::message::ContentPart::Text {
            text: "done".to_owned(),
        }]);
        assert_eq!(last_reply(&history).as_deref(), Some("done"));
    }

    #[test]
    fn the_last_reply_is_the_most_recent_one() {
        let mut history = History::new();
        for text in ["first", "second"] {
            history.push_assistant(vec![rune_net::message::ContentPart::Text {
                text: text.to_owned(),
            }]);
        }
        assert_eq!(last_reply(&history).as_deref(), Some("second"));
    }

    #[test]
    fn a_reply_holds_no_tool_call_arguments() {
        // A tool call carries JSON the user never wrote, so copying it would
        // paste an argument list into whatever they are working on.
        let mut history = History::new();
        history.push_assistant(vec![
            rune_net::message::ContentPart::Text {
                text: "looking".to_owned(),
            },
            rune_net::message::ContentPart::ToolCall {
                id: rune_core::id::ToolCallId::new("c1").expect("id"),
                name: "shell".to_owned(),
                arguments: "{\"command\":\"rm -rf /\"}".to_owned(),
            },
        ]);
        let reply = last_reply(&history).expect("a reply");
        assert_eq!(reply, "looking");
        assert!(!reply.contains("rm -rf"), "{reply}");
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
    fn the_copy_and_new_commands_are_recognized() {
        for (name, expected) in [
            ("copy", Handled::Copy(String::new())),
            ("new", Handled::NewSession),
            ("fork", Handled::Fork),
        ] {
            let mut output = Vec::new();
            let action = handle_command(
                name,
                "",
                &empty_commands(),
                None,
                Utf8Path::new("/w"),
                &test_info(),
                &mut output,
            )
            .expect("handled");
            assert_eq!(action, expected, "/{name}");
        }
    }

    #[test]
    fn terminal_setup_is_a_listed_command() {
        assert!(rune_term::commands::find("terminal-setup").is_some());
        let mut output = Vec::new();
        let action = handle_command(
            "terminal-setup",
            "",
            &empty_commands(),
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        assert_eq!(action, Handled::TerminalSetup);
        assert!(output.is_empty());
    }

    #[test]
    fn starting_a_new_session_repoints_the_status_line() {
        let host = test_host();
        assert_eq!(host.session_id_name(), "sessiontest1");
        host.set_session_id("another0session");
        assert_eq!(host.session_id_name(), "another0session");
        let info = host.info("p", "e");
        assert_eq!(info.session_id, "another0session");
    }

    #[test]
    fn starting_a_new_session_forgets_the_old_context_reading() {
        let host = test_host();
        host.record_context_size(4_000);
        let info = host.info("p", "e");
        assert_eq!(info.context_used, 4_000);
        host.forget_context();
        let info = host.info("p", "e");
        assert_eq!(info.context_used, 0);
    }

    #[test]
    fn the_dropdown_offers_a_command_being_typed() {
        let commands = command_candidates(&[]);
        let theme = Theme::no_color();
        let rows = completion_rows(
            &commands,
            "/mod",
            0,
            &theme,
            ColorDepth::Ansi256,
            usize::MAX,
        );
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(rows[0].starts_with("> /model"), "{rows:?}");
        assert!(rows[1].starts_with("  /models"), "{rows:?}");
        // Each row carries what the command does, which is what makes the list
        // usable without trying every name.
        assert!(rows[0].contains("choose a model"), "{rows:?}");
        assert!(rows[1].contains("same as"), "{rows:?}");
    }

    #[test]
    fn discovered_custom_command_completes_and_expands_for_review() {
        let temp = tempfile::tempdir().expect("workspace");
        let root = Utf8PathBuf::from_path_buf(temp.path().to_owned()).expect("UTF-8");
        std::fs::create_dir_all(root.join(".rune/commands")).expect("commands directory");
        std::fs::write(
            root.join(".rune/commands/audit-command.md"),
            "Describe audit command files.",
        )
        .expect("command file");
        let discovery = rune_context::commands::discover(&root, &root.join("config"))
            .expect("discover commands");
        assert!(discovery.warnings.is_empty());
        let commands = command_candidates(&discovery.commands);
        let theme = Theme::no_color();
        let context = ExecutionContext::new(root.clone());
        let limits = rune_tools::workspace::FileLimits::default();

        for key in [KeyAction::Complete, KeyAction::Submit] {
            let mut reader = rune_term::input::KeyReader::new();
            reader.replace("/audit");
            let mut selected = 0;
            let rows = completion_rows(
                &commands,
                reader.line(),
                selected,
                &theme,
                ColorDepth::Ansi256,
                8,
            );
            assert_eq!(rows, ["> /audit-command  Describe audit command files."]);
            assert_eq!(completion_matches(&commands, reader.line()), 1);
            assert!(!path_key(
                &commands,
                key,
                &mut reader,
                &mut None,
                &mut selected,
                &context,
                &limits,
                &crate::file_index::SharedIndex::default(),
            ));
            assert!(matches!(
                idle_key(
                    &commands,
                    key,
                    &mut reader,
                    &mut selected,
                    &rows,
                    &[],
                    &mut IdleGestures::default()
                ),
                Idle::Stay
            ));
            assert_eq!(reader.line(), "/audit-command");

            let rows = completion_rows(
                &commands,
                reader.line(),
                selected,
                &theme,
                ColorDepth::Ansi256,
                8,
            );
            let Idle::Submit(Input::Command { name, arguments }) = idle_key(
                &commands,
                KeyAction::Submit,
                &mut reader,
                &mut selected,
                &rows,
                &[],
                &mut IdleGestures::default(),
            ) else {
                panic!("a complete custom command must submit");
            };
            assert_eq!(name, "audit-command");
            assert!(arguments.is_empty());
            let result = handle_command(
                &name,
                &arguments,
                &discovery,
                None,
                &root,
                &test_info(),
                &mut Vec::new(),
            )
            .expect("expand command");
            assert_eq!(
                result,
                Handled::Expand {
                    text: "Describe audit command files.".to_owned(),
                    model: None,
                }
            );
        }
    }

    #[test]
    fn custom_completion_navigation_includes_project_and_user_commands() {
        let temp = tempfile::tempdir().expect("workspace");
        let root = Utf8PathBuf::from_path_buf(temp.path().to_owned()).expect("UTF-8");
        std::fs::create_dir_all(root.join(".rune/commands")).expect("project commands");
        std::fs::create_dir_all(root.join("config/commands")).expect("user commands");
        for index in 0..8 {
            std::fs::write(
                root.join(format!(".rune/commands/audit-{index}.md")),
                "Audit the workspace.",
            )
            .expect("project command");
        }
        std::fs::write(root.join(".rune/commands/model.md"), "Shadow the builtin.")
            .expect("conflicting builtin name");
        std::fs::write(
            root.join("config/commands/model-notes.md"),
            "---\ndescription: Describe a model\nargument-hint: <id>\n---\nDescribe $1.",
        )
        .expect("user command");
        let discovery = rune_context::commands::discover(&root, &root.join("config"))
            .expect("discover commands");
        let commands = command_candidates(&discovery.commands);
        assert_eq!(commands.len(), rune_term::commands::BUILTINS.len() + 9);
        let theme = Theme::no_color();
        let rows = completion_rows(&commands, "/mod", 2, &theme, ColorDepth::Ansi256, 8);
        assert_eq!(rows.len(), 3);
        assert!(rows[0].starts_with("  /model [id]"));
        assert!(rows[1].starts_with("  /models"));
        assert!(rows[2].starts_with("> /model-notes <id>"));
        assert!(rows[2].contains("Describe a model"));
        assert_eq!(
            open_completion(&commands, "/mod", &rows, 2)
                .expect("user candidate")
                .name,
            "model-notes"
        );
        for line in ["/model-notes arg", "/audit-0 ", "/unknown", "prompt"] {
            assert!(completion_rows(&commands, line, 0, &theme, ColorDepth::Ansi256, 8).is_empty());
            assert_eq!(completion_matches(&commands, line), 0);
        }

        // Arrows reach every candidate even when only one menu row fits.
        for prefix in ["/", "/audit"] {
            let matches = matching_commands(&commands, prefix);
            for room in [1, 2, 8] {
                let mut reader = rune_term::input::KeyReader::new();
                reader.replace(prefix);
                let mut selected = 0;
                for expected in &matches {
                    let rows = completion_rows(
                        &commands,
                        prefix,
                        selected,
                        &theme,
                        ColorDepth::Ansi256,
                        room,
                    );
                    assert!(rows.len() <= room);
                    assert!(
                        rows.iter()
                            .any(|row| row.starts_with(&format!("> /{}", expected.name)))
                    );
                    assert_eq!(
                        open_completion(&commands, prefix, &rows, selected)
                            .expect("selected candidate")
                            .name,
                        expected.name
                    );
                    assert!(matches!(
                        idle_key(
                            &commands,
                            KeyAction::Down,
                            &mut reader,
                            &mut selected,
                            &rows,
                            &[],
                            &mut IdleGestures::default()
                        ),
                        Idle::Stay
                    ));
                    assert_eq!(reader.line(), prefix);
                }
                assert_eq!(selected, matches.len() - 1);
                let rows = completion_rows(
                    &commands,
                    prefix,
                    selected,
                    &theme,
                    ColorDepth::Ansi256,
                    room,
                );
                assert!(matches!(
                    idle_key(
                        &commands,
                        KeyAction::Up,
                        &mut reader,
                        &mut selected,
                        &rows,
                        &[],
                        &mut IdleGestures::default()
                    ),
                    Idle::Stay
                ));
                assert_eq!(selected, matches.len() - 2);
                let rows = completion_rows(
                    &commands,
                    prefix,
                    selected,
                    &theme,
                    ColorDepth::Ansi256,
                    room,
                );
                let expected = matches[selected].name;
                assert!(matches!(
                    idle_key(
                        &commands,
                        KeyAction::Complete,
                        &mut reader,
                        &mut selected,
                        &rows,
                        &[],
                        &mut IdleGestures::default()
                    ),
                    Idle::Stay
                ));
                assert_eq!(reader.line(), format!("/{expected}"));
                assert_eq!(selected, 0);
            }
        }
    }

    #[test]
    fn path_menus_scroll_with_the_selection_and_keep_within_available_rows() {
        let paths = crate::path_completion::Paths {
            range: 5..7,
            matches: (0..15)
                .map(|index| format!("'fixture {index:02}.txt'"))
                .collect(),
        };
        for selected in 0..paths.matches.len() {
            for room in 1..=8 {
                let rows = path_completion_rows(
                    &paths,
                    selected,
                    &Theme::no_color(),
                    ColorDepth::Ansi256,
                    room,
                );
                assert!(rows.len() <= room);
                assert!(
                    rows.contains(&format!("> {}", paths.matches[selected])),
                    "{rows:?}"
                );
                assert!(rows.iter().all(|row| !row.contains('\u{1b}')));
            }
        }
        assert!(
            path_completion_rows(&paths, 0, &Theme::no_color(), ColorDepth::Ansi256, 0).is_empty()
        );
    }

    #[test]
    fn tab_completes_one_match_without_opening_a_menu_or_changing_slash_commands() {
        let commands = command_candidates(&[]);
        let temp = tempfile::tempdir().expect("workspace");
        let root = Utf8PathBuf::from_path_buf(temp.path().to_owned()).expect("UTF-8");
        std::fs::write(root.join("fixture space.txt"), "fixture").expect("file");
        let context = ExecutionContext::new(root);
        let limits = rune_tools::workspace::FileLimits::default();
        let mut reader = rune_term::input::KeyReader::new();
        let mut paths = None;
        let mut selected = 0;
        reader.replace("read ./fi");
        assert!(path_key(
            &commands,
            KeyAction::Complete,
            &mut reader,
            &mut paths,
            &mut selected,
            &context,
            &limits,
            &crate::file_index::SharedIndex::default(),
        ));
        assert_eq!(reader.line(), "read './fixture space.txt'");
        assert!(paths.is_none());
        for line in ["/mod", "/help fixture", "/zzz"] {
            reader.replace(line);
            assert!(!path_key(
                &commands,
                KeyAction::Complete,
                &mut reader,
                &mut paths,
                &mut selected,
                &context,
                &limits,
                &crate::file_index::SharedIndex::default(),
            ));
            assert_eq!(reader.line(), line);
        }
    }

    #[test]
    fn a_bare_slash_offers_a_window_and_says_how_many_there_are() {
        let commands = command_candidates(&[]);
        // Every command matches a bare slash. Drawing all of them would swallow
        // the screen for a list a reader only ever takes the top few rows of, so
        // a window is shown with a row saying how far through it is.
        let theme = Theme::no_color();
        let rows = completion_rows(&commands, "/", 0, &theme, ColorDepth::Ansi256, usize::MAX);
        let total = rune_term::commands::BUILTINS.len();
        assert_eq!(rows.len(), COMPLETION_WINDOW.saturating_add(1), "{rows:?}");
        assert!(rows[0].starts_with("> /model"), "{rows:?}");
        assert!(
            rows.last().is_some_and(|r| r.contains("1-6 of")),
            "{rows:?}"
        );
        assert!(
            rows.last().is_some_and(|r| r.contains(&total.to_string())),
            "{rows:?}"
        );
    }

    #[test]
    fn a_list_that_fits_carries_no_position_row() {
        let commands = command_candidates(&[]);
        let theme = Theme::no_color();
        let rows = completion_rows(
            &commands,
            "/mod",
            0,
            &theme,
            ColorDepth::Ansi256,
            usize::MAX,
        );
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(!rows.iter().any(|r| r.contains(" of ")), "{rows:?}");
    }

    #[test]
    fn the_window_follows_the_selection_without_the_input_moving() {
        // The highlight moves down a fixed screen until it reaches the last row,
        // and only then does the window scroll. That is what keeps the list from
        // jumping on every key.
        let count = rune_term::commands::BUILTINS.len();
        // Inside the first screenful the window does not move.
        assert_eq!(
            completion_window(count, 0, COMPLETION_WINDOW),
            0..COMPLETION_WINDOW
        );
        assert_eq!(
            completion_window(count, COMPLETION_WINDOW - 1, COMPLETION_WINDOW),
            0..COMPLETION_WINDOW
        );
        // Past it, the selection stays on the last visible row.
        let scrolled = completion_window(count, COMPLETION_WINDOW, COMPLETION_WINDOW);
        assert_eq!(scrolled, 1..COMPLETION_WINDOW.saturating_add(1));
        // And the end of the list is reachable rather than cut off.
        let last = completion_window(count, count.saturating_sub(1), COMPLETION_WINDOW);
        assert_eq!(last.end, count);
    }

    #[test]
    fn a_window_never_looks_past_the_end_of_a_short_list() {
        assert_eq!(completion_window(2, 0, COMPLETION_WINDOW), 0..2);
        assert_eq!(completion_window(0, 0, COMPLETION_WINDOW), 0..0);
        // A selection past the end is clamped rather than panicking.
        let count = rune_term::commands::BUILTINS.len();
        assert!(completion_window(count, 999, COMPLETION_WINDOW).end <= count);
    }

    #[test]
    fn the_highlight_is_always_inside_the_window() {
        let commands = command_candidates(&[]);
        // A highlight scrolled out of view would make the list unusable: the
        // user is moving something they cannot see.
        let theme = Theme::no_color();
        let count = rune_term::commands::BUILTINS.len();
        for selected in 0..count {
            let rows = completion_rows(
                &commands,
                "/",
                selected,
                &theme,
                ColorDepth::Ansi256,
                usize::MAX,
            );
            let marked = rows.iter().filter(|r| r.starts_with('>')).count();
            assert_eq!(marked, 1, "selection {selected} marked {marked} rows");
        }
    }

    #[test]
    fn short_completion_menus_keep_every_command_visible_and_selectable() {
        let commands = command_candidates(&[]);
        let theme = Theme::no_color();
        let count = rune_term::commands::BUILTINS.len();
        for room in 1..=8 {
            for selected in 0..count {
                let rows =
                    completion_rows(&commands, "/", selected, &theme, ColorDepth::Ansi256, room);
                assert!(rows.len() <= room, "{rows:?}");
                let chosen = open_completion(&commands, "/", &rows, selected).expect("completion");
                assert!(
                    rows.iter()
                        .any(|row| row.starts_with(&format!("> /{}", chosen.name))),
                    "selection {selected} is hidden: {rows:?}"
                );
            }
        }
        assert!(completion_rows(&commands, "/", 0, &theme, ColorDepth::Ansi256, 0).is_empty());
    }

    #[test]
    fn model_menus_keep_the_selection_visible_after_resizing_and_narrowing() {
        let theme = Theme::no_color();
        let mut picker = rune_term::picker::Picker::new(
            "models from fixture",
            (1..=15).map(|index| format!("model-{index:02}")).collect(),
            rune_term::picker::DEFAULT_WINDOW,
        );
        picker.to(14);
        for room in [16, 4, 3, 2, 1, 16] {
            let menu = picker_menu(&mut picker, &theme, ColorDepth::Ansi256, room);
            assert!(menu.len() <= room, "{menu:?}");
            assert_eq!(picker.selected(), Some("model-15"));
            assert!(menu.iter().any(|row| row == "> model-15"), "{menu:?}");
        }
        assert!(picker_menu(&mut picker, &theme, ColorDepth::Ansi256, 0).is_empty());
        picker.set_query("model-03");
        let menu = picker_menu(&mut picker, &theme, ColorDepth::Ansi256, 4);
        assert!(menu.iter().any(|row| row == "> model-03"), "{menu:?}");
        assert!(!menu.iter().any(|row| row.contains(" of ")), "{menu:?}");
        picker.set_query("missing");
        let menu = picker_menu(&mut picker, &theme, ColorDepth::Ansi256, 1);
        assert_eq!(menu.len(), 1);
        assert!(menu[0].contains("no match"), "{menu:?}");
    }

    #[test]
    fn accepting_uses_the_selection_the_window_is_showing() {
        let commands = command_candidates(&[]);
        // The position row must not be mistaken for a command.
        let theme = Theme::no_color();
        let rows = completion_rows(&commands, "/", 0, &theme, ColorDepth::Ansi256, usize::MAX);
        let chosen = open_completion(&commands, "/", &rows, 0).expect("a completion");
        assert_eq!(chosen.name, "model");
        // Every command is reachable, including the ones past the first window:
        // clamping on the drawn rows instead of the matches left the tail of the
        // list unselectable.
        let last = rune_term::commands::BUILTINS.len().saturating_sub(1);
        let rows = completion_rows(
            &commands,
            "/",
            last,
            &theme,
            ColorDepth::Ansi256,
            usize::MAX,
        );
        assert!(rows.iter().any(|r| r.starts_with('>')), "{rows:?}");
        let chosen = open_completion(&commands, "/", &rows, last).expect("a completion");
        assert_eq!(chosen.name, "quit");
    }

    #[test]
    fn the_dropdown_is_absent_unless_a_command_is_being_typed() {
        let commands = command_candidates(&[]);
        let theme = Theme::no_color();
        for line in ["", "hello", "/help me", "/model x", "a/b", "/zzz"] {
            assert!(
                completion_rows(&commands, line, 0, &theme, ColorDepth::Ansi256, usize::MAX)
                    .is_empty(),
                "{line:?} offered rows"
            );
        }
        // A whole command name is still offered, so the row does not vanish as
        // the last letter is typed.
        assert!(
            !completion_rows(
                &commands,
                "/help",
                0,
                &theme,
                ColorDepth::Ansi256,
                usize::MAX
            )
            .is_empty()
        );
    }

    #[test]
    fn the_highlighted_row_is_the_one_the_arrows_moved_to() {
        let commands = command_candidates(&[]);
        let theme = Theme::no_color();
        let first = completion_rows(
            &commands,
            "/mod",
            0,
            &theme,
            ColorDepth::Ansi256,
            usize::MAX,
        );
        assert!(first[0].starts_with('>'), "{first:?}");
        let second = completion_rows(
            &commands,
            "/mod",
            1,
            &theme,
            ColorDepth::Ansi256,
            usize::MAX,
        );
        assert!(second[1].starts_with('>'), "{second:?}");
        assert!(second[0].starts_with("  "), "{second:?}");
    }

    #[test]
    fn the_rows_line_up_their_descriptions() {
        let commands = command_candidates(&[]);
        let theme = Theme::no_color();
        let rows = completion_rows(
            &commands,
            "/mod",
            0,
            &theme,
            ColorDepth::Ansi256,
            usize::MAX,
        );
        let summaries = rune_term::commands::matching("mod");
        let columns: Vec<usize> = rows
            .iter()
            .zip(summaries.iter())
            .map(|(row, entry)| {
                row.find(entry.summary)
                    .unwrap_or_else(|| panic!("no summary in {row:?}"))
            })
            .collect();
        assert_eq!(columns.len(), rows.len(), "{rows:?}");
        for column in &columns {
            assert_eq!(*column, columns[0], "the rows are ragged: {rows:?}");
        }
    }

    #[test]
    fn accepting_the_highlighted_row_names_it() {
        let commands = command_candidates(&[]);
        // Tab completes to the highlighted command, and Enter takes it too when
        // the name is not yet whole, so a half-typed command is never run.
        let theme = Theme::no_color();
        let rows = completion_rows(
            &commands,
            "/mod",
            0,
            &theme,
            ColorDepth::Ansi256,
            usize::MAX,
        );
        let chosen = open_completion(&commands, "/mod", &rows, 0).expect("a completion");
        assert_eq!(chosen.name, "model");
        let rows = completion_rows(
            &commands,
            "/mod",
            1,
            &theme,
            ColorDepth::Ansi256,
            usize::MAX,
        );
        let chosen = open_completion(&commands, "/mod", &rows, 1).expect("a completion");
        assert_eq!(chosen.name, "models");
        // With no dropdown there is nothing to accept.
        assert!(open_completion(&commands, "hello", &[], 0).is_none());
    }

    #[test]
    fn a_colorless_theme_emits_no_escapes_in_the_dropdown() {
        let commands = command_candidates(&[]);
        let theme = Theme::no_color();
        let plain = completion_rows(
            &commands,
            "/mod",
            0,
            &theme,
            ColorDepth::Ansi256,
            usize::MAX,
        );
        assert!(!plain.is_empty(), "nothing matched");
        for row in plain {
            assert!(!row.contains('\u{1b}'), "{row:?}");
        }
        // A colored theme does style them.
        let styled_rows = completion_rows(
            &commands,
            "/mod",
            0,
            &Theme::dark(),
            ColorDepth::TrueColor,
            usize::MAX,
        );
        assert!(
            styled_rows.iter().any(|r| r.contains('\u{1b}')),
            "{styled_rows:?}"
        );
    }

    #[test]
    fn the_help_text_names_the_commands_that_exist() {
        // A command that is handled but unlisted is one nobody finds.
        let mut output = Vec::new();
        handle_command(
            "help",
            "",
            &empty_commands(),
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        let text = String::from_utf8_lossy(&output);
        for command in [
            "/model", "/models", "/status", "/cost", "/compact", "/undo", "/copy", "/new",
            "/rename", "/tree",
        ] {
            assert!(text.contains(command), "{command} is missing from: {text}");
        }
    }

    #[test]
    fn the_quit_command_leaves_the_shell() {
        let mut output = Vec::new();
        assert_eq!(
            handle_command(
                "quit",
                "",
                &empty_commands(),
                None,
                Utf8Path::new("/w"),
                &test_info(),
                &mut output
            )
            .expect("handled"),
            Handled::Exit
        );
        assert_eq!(
            handle_command(
                "exit",
                "",
                &empty_commands(),
                None,
                Utf8Path::new("/w"),
                &test_info(),
                &mut output
            )
            .expect("handled"),
            Handled::Exit
        );
    }

    #[test]
    fn a_command_model_applies_to_one_turn() {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        let requests: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
        let seen = Arc::clone(&requests);
        // Not joined: a session that sent fewer requests than expected leaves
        // this thread waiting, and the assertions below report it instead.
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.expect("accept");
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .expect("timeout");
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                let mut length = 0;
                loop {
                    line.clear();
                    reader.read_line(&mut line).expect("header");
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().expect("length");
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).expect("request body");
                seen.lock()
                    .expect("requests")
                    .push(serde_json::from_slice::<serde_json::Value>(&body).expect("JSON"));
                let response = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\n",
                    "data: [DONE]\n\n"
                );
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).expect("response");
            }
        });

        let temp = tempfile::tempdir().expect("root");
        let root = Utf8PathBuf::from_path_buf(temp.path().to_owned()).expect("utf8");
        let workspace = root.join("work");
        std::fs::create_dir_all(workspace.join(".claude/commands")).expect("commands");
        std::fs::write(
            workspace.join(".claude/commands/quick.md"),
            "---\ndescription: Quick answer\nmodel: claude-haiku-4-5\nallowed-tools: Bash(git *)\n---\nAnswer briefly: $ARGUMENTS\n",
        )
        .expect("command file");

        let paths = Paths {
            config_root: root.join("config"),
            state_root: root.join("state"),
            data_root: root.join("data"),
        };
        let settings = Settings {
            model: "session-model".to_owned(),
            offline: true,
            ..Settings::default()
        };
        let endpoint = Endpoint::new(format!("http://{address}/v1"), "k").offline(true);
        let mut config = assemble(&settings, &paths, &workspace, endpoint, None).expect("session");
        config.accessible = true;

        let output: Arc<Mutex<Vec<u8>>> = Arc::default();
        let input = "/quick \"two words\"\nfirst\n/quick again\n/status\nsecond\n/quit\n";
        let code = run(
            config,
            std::io::Cursor::new(input),
            SharedBuffer(Arc::clone(&output)),
        )
        .expect("session");
        assert_eq!(code, 0);

        let text = String::from_utf8_lossy(&output.lock().expect("output")).into_owned();
        assert!(
            text.contains("the turn uses model claude-haiku-4-5"),
            "{text}"
        );
        assert!(text.contains("Answer briefly: two words"), "{text}");
        assert_eq!(
            text.matches("/quick: ignored frontmatter key allowed-tools")
                .count(),
            1,
            "{text}"
        );
        let requests = requests.lock().expect("requests");
        let models: Vec<&str> = requests
            .iter()
            .map(|body| body["model"].as_str().expect("model"))
            .collect();
        // The second command's model was dropped by the command after it.
        assert_eq!(models, ["claude-haiku-4-5", "session-model"], "{text}");
    }

    #[test]
    fn help_lists_ignored_directives_once() {
        let mut discovery = rune_context::commands::Discovery::default();
        for (name, ignored) in [
            (
                "commit",
                vec![
                    "frontmatter key allowed-tools".to_owned(),
                    "!`command` lines (2)".to_owned(),
                ],
            ),
            ("plain", Vec::new()),
        ] {
            discovery.commands.push(rune_context::commands::Command {
                name: name.to_owned(),
                description: "does a thing".to_owned(),
                argument_hint: None,
                body: "Body".to_owned(),
                model: None,
                ignored,
                origin: rune_context::commands::Origin::Project,
                source: None,
            });
        }

        let mut output = Vec::new();
        handle_command(
            "help",
            "",
            &discovery,
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        let text = String::from_utf8_lossy(&output);
        let lines: Vec<&str> = text
            .lines()
            .filter(|line| line.contains("ignored"))
            .collect();
        assert_eq!(
            lines,
            ["/commit: ignored frontmatter key allowed-tools, !`command` lines (2)"],
            "{text}"
        );
        let listing = text.find("/plain").expect("listing");
        let notice = text.find("/commit: ignored").expect("notice");
        assert!(listing < notice, "the notice follows the listing: {text}");
    }

    #[test]
    fn a_command_with_an_unterminated_quote_expands_nothing() {
        let mut discovery = rune_context::commands::Discovery::default();
        discovery.commands.push(rune_context::commands::Command {
            name: "fix".to_owned(),
            description: "Fix it".to_owned(),
            argument_hint: None,
            body: "Fix $ARGUMENTS".to_owned(),
            model: Some("claude-haiku-4-5".to_owned()),
            ignored: Vec::new(),
            origin: rune_context::commands::Origin::Project,
            source: None,
        });

        let mut output = Vec::new();
        let handled = handle_command(
            "fix",
            "\"open",
            &discovery,
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        assert_eq!(handled, Handled::Continue);
        let text = String::from_utf8_lossy(&output);
        assert!(text.contains("unterminated quote"), "{text}");
        assert!(text.contains("hint: close the quote"), "{text}");

        let quoted = handle_command(
            "fix",
            "\"two words\" three",
            &discovery,
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut Vec::new(),
        )
        .expect("handled");
        assert_eq!(
            quoted,
            Handled::Expand {
                text: "Fix two words three".to_owned(),
                model: Some("claude-haiku-4-5".to_owned()),
            }
        );
    }

    #[test]
    fn custom_expansion_fills_the_draft() {
        let mut discovery = rune_context::commands::Discovery::default();
        discovery.commands.push(rune_context::commands::Command {
            name: "greet".to_owned(),
            description: "Greet".to_owned(),
            argument_hint: Some("<name>".to_owned()),
            body: "say hello to $1".to_owned(),
            model: None,
            ignored: Vec::new(),
            origin: rune_context::commands::Origin::Project,
            source: None,
        });
        let handled = handle_command(
            "greet",
            "Ana",
            &discovery,
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut Vec::new(),
        )
        .expect("handled");
        let Handled::Expand { text, model } = handled else {
            panic!("not an expansion: {handled:?}");
        };
        let mut reader = rune_term::input::KeyReader::new();
        let note = expand_into_draft(&mut reader, true, "greet", &text, model.as_deref());
        assert_eq!(reader.line(), "say hello to Ana");
        assert_eq!(
            note,
            "/greet expanded into the draft; edit it, then press enter"
        );
        assert!(!note.contains("say hello"), "{note}");

        let mut piped = rune_term::input::KeyReader::new();
        let shown = expand_into_draft(&mut piped, false, "greet", &text, Some("m1"));
        assert_eq!(
            shown,
            "/greet expanded; the turn uses model m1:\nsay hello to Ana"
        );
        let candidates = command_candidates(&discovery.commands);
        let theme = Theme::no_color();
        let rows = completion_rows(&candidates, "/gree", 0, &theme, ColorDepth::Ansi256, 8);
        assert!(rows[0].starts_with("> /greet <name>"), "{rows:?}");
    }

    #[test]
    fn a_question_during_a_turn_joins_its_last_request() {
        use crate::helper_usage::fixture::{answer_one, anthropic_reply};
        let (port, body) = answer_one(anthropic_reply("It is forty-two.", "end_turn"));
        let mut host = test_host();
        host.dialect = Box::new(rune_net::anthropic::Anthropic);
        host.permission_settings.provider = rune_core::config::Provider::Anthropic;
        *lock_value(&host.endpoint) = Endpoint::new(format!("http://127.0.0.1:{port}"), "k");
        let discovery = empty_commands();
        let paths = Paths::resolve(Some("/tmp"), None, None, None, Some("/tmp/rune-state"));
        let context = TurnCommands {
            commands: &discovery,
            provider: "anthropic",
            endpoint: "e",
            workspace: Utf8Path::new("/w"),
            paths: &paths,
        };
        // Nothing has been sent, so there is nothing to join.
        let early = turn_command(&host, &context, "btw", "why?");
        assert!(early[0].contains("has not sent anything yet"), "{early:?}");
        assert_eq!(turn_command(&host, &context, "btw", ""), [aside::USAGE]);

        let mut history = History::new();
        history.push_user("find the answer");
        prepare_next(&host, &mut history);
        assert_eq!(
            turn_command(&host, &context, "btw", "why?"),
            [aside::ASKING]
        );
        let body: serde_json::Value =
            serde_json::from_str(&body.join().expect("one request")).expect("body");
        let sent = body["messages"].to_string();
        let asked = sent.find("why?").expect("the question");
        assert!(
            sent.find("find the answer").expect("the turn") < asked,
            "{sent}"
        );
        assert_eq!(body["system"][0]["text"], "Be brief.");

        let started = std::time::Instant::now();
        while !host.show_asides() {
            assert!(started.elapsed().as_secs() < 20, "no answer landed");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!host.asides.pending());
        assert_eq!(history.len(), 1);
        assert_eq!(lock_value(&host.totals).requests, 1, "it was not counted");
    }

    #[test]
    fn turn_safe_commands_are_recognised() {
        assert_eq!(turn_command_kind("status", false), TurnCommandKind::Run);
        assert_eq!(turn_command_kind("effort", false), TurnCommandKind::Run);
        assert_eq!(turn_command_kind("tasks", false), TurnCommandKind::Run);
        assert_eq!(turn_command_kind("model", false), TurnCommandKind::Later);
        assert_eq!(turn_command_kind("compact", false), TurnCommandKind::Later);
        assert_eq!(turn_command_kind("greet", true), TurnCommandKind::Later);
        // A partial name or a path is text for the model.
        assert_eq!(turn_command_kind("stat", false), TurnCommandKind::Steer);
        assert_eq!(turn_command_kind("usr/bin", false), TurnCommandKind::Steer);
        for name in TURN_SAFE_COMMANDS {
            assert!(
                rune_term::commands::find(name).is_none()
                    || turn_command_kind(name, false) == TurnCommandKind::Run,
                "{name}"
            );
        }
        assert_eq!(
            Input::parse("/status extra"),
            Input::Command {
                name: "status".to_owned(),
                arguments: "extra".to_owned()
            }
        );
    }

    #[test]
    fn values_mark_the_current_permission_mode() {
        let mut host = test_host();
        *host.mode.get_mut().expect("mode") = PermissionMode::Auto;
        let values = command_values(&host, "permissions").expect("permissions values");
        let names: Vec<&str> = values.0.iter().map(|value| value.value.as_str()).collect();
        assert_eq!(names, ["ask", "auto", "full_access"]);
        let theme = Theme::no_color();
        let rows = value_rows(
            &matching_values(&values, ""),
            values.1.as_deref(),
            0,
            &theme,
            ColorDepth::Ansi256,
            8,
        );
        assert_eq!(rows, ["> ask", "  auto (current)", "  full_access"]);
        let narrowed = matching_values(&values, "fa");
        assert_eq!(narrowed.len(), 1);
        assert_eq!(narrowed[0].value, "full_access");
        assert!(command_values(&host, "compact").is_none());

        assert_eq!(value_query("/permissions "), Some(("permissions", "", 13)));
        assert_eq!(
            value_query("/permissions au"),
            Some(("permissions", "au", 13))
        );
        assert_eq!(value_query("/permissions a b"), None);
        assert_eq!(value_query("/permissions"), None);

        let mut reader = rune_term::input::KeyReader::new();
        reader.replace("/permissions ");
        let mut selected = 0;
        assert!(value_key(
            KeyAction::Down,
            &mut reader,
            &values,
            &mut selected
        ));
        assert_eq!(selected, 1);
        assert!(value_key(
            KeyAction::Complete,
            &mut reader,
            &values,
            &mut selected
        ));
        assert_eq!(reader.line(), "/permissions auto");
        // A complete value runs on Enter rather than being replaced.
        assert!(!value_key(
            KeyAction::Submit,
            &mut reader,
            &values,
            &mut selected
        ));
        reader.replace("/permissions fu");
        assert!(value_key(
            KeyAction::Submit,
            &mut reader,
            &values,
            &mut selected
        ));
        assert_eq!(reader.line(), "/permissions full_access");
    }

    #[test]
    fn a_user_command_expands_for_review_instead_of_running() {
        let mut discovery = rune_context::commands::Discovery::default();
        discovery.commands.push(rune_context::commands::Command {
            name: "fix".to_owned(),
            description: "Fix it".to_owned(),
            argument_hint: None,
            body: "Fix $1 now".to_owned(),
            model: None,
            ignored: Vec::new(),
            origin: rune_context::commands::Origin::Project,
            source: None,
        });

        let mut output = Vec::new();
        let handled = handle_command(
            "fix",
            "parser",
            &discovery,
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        assert_eq!(
            handled,
            Handled::Expand {
                text: "Fix parser now".to_owned(),
                model: None,
            }
        );
    }

    #[test]
    fn a_command_missing_its_argument_reports_instead_of_expanding() {
        let mut discovery = rune_context::commands::Discovery::default();
        discovery.commands.push(rune_context::commands::Command {
            name: "fix".to_owned(),
            description: "Fix it".to_owned(),
            argument_hint: None,
            body: "Fix $1 now".to_owned(),
            model: None,
            ignored: Vec::new(),
            origin: rune_context::commands::Origin::Project,
            source: None,
        });

        let mut output = Vec::new();
        let handled = handle_command(
            "fix",
            "",
            &discovery,
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        assert_eq!(handled, Handled::Continue);
        let text = String::from_utf8_lossy(&output);
        assert!(text.contains("$1"), "{text}");
    }

    #[test]
    fn help_reports_a_command_file_that_was_skipped() {
        let mut discovery = rune_context::commands::Discovery::default();
        discovery.warnings.push(rune_context::commands::Warning {
            path: Utf8PathBuf::from("/p/.rune/commands/help.md"),
            reason: "`/help` is a built-in command, so this file was skipped".to_owned(),
        });

        let mut output = Vec::new();
        handle_command(
            "help",
            "",
            &discovery,
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        let text = String::from_utf8_lossy(&output);
        assert!(text.contains("skipped"), "{text}");
        assert!(text.contains("built-in"), "{text}");
    }

    #[test]
    fn help_lists_the_commands() {
        let mut output = Vec::new();
        handle_command(
            "help",
            "",
            &empty_commands(),
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        let text = String::from_utf8_lossy(&output);
        assert!(text.contains("/help"));
        assert!(text.contains("/quit"));
    }

    #[test]
    fn a_session_driven_by_a_script_runs_every_line() {
        let mut source = ScriptedSource::new(["first", "second", "/quit", "never"]);
        let mut seen = 0_usize;
        {
            let mut shell = Shell::new(&mut source);
            let reason = shell
                .run(|input| {
                    seen = seen.saturating_add(1);
                    match input {
                        Input::Command { name, .. } if name == "quit" => Ok(Action::Exit),
                        _ => Ok(Action::Continue),
                    }
                })
                .expect("ran");
            assert_eq!(reason, ExitReason::Requested);
        }
        // The line after the exit was never read.
        assert_eq!(seen, 3);
    }

    #[test]
    fn a_reported_turn_yields_its_text_as_lines() {
        let host = test_host();
        let outcome = turn::TurnOutcome {
            error: None,
            judge: None,
            stop_reason: StopReason::Completed,
            text: "the answer".to_owned(),
            answer: String::new(),
            narration: Vec::new(),
            reasoning: String::new(),
            usage: rune_net::stream::Usage::default(),
            last_request: rune_net::stream::Usage::default(),
            steps: 1,
            verification: turn::Verification::NotApplicable,
            checks: rune_agent::verify::CheckSummary::default(),
            calls: Vec::new(),
            repairs: Vec::new(),
            repaired_calls: 0,
        };
        let lines = report_turn(&outcome, &host, "").expect("reported");
        assert!(
            lines.iter().any(|line| line.contains("the answer")),
            "{lines:?}"
        );
    }

    #[test]
    fn reporting_a_step_limit_names_it() {
        let host = test_host();
        let outcome = turn::TurnOutcome {
            error: None,
            judge: None,
            stop_reason: StopReason::StepLimit,
            text: String::new(),
            answer: String::new(),
            narration: Vec::new(),
            reasoning: String::new(),
            usage: rune_net::stream::Usage::default(),
            last_request: rune_net::stream::Usage::default(),
            steps: 40,
            verification: turn::Verification::NotApplicable,
            checks: rune_agent::verify::CheckSummary::default(),
            calls: Vec::new(),
            repairs: Vec::new(),
            repaired_calls: 0,
        };
        let lines = report_turn(&outcome, &host, "").expect("reported");
        assert!(
            lines.iter().any(|line| line.contains("step limit")),
            "{lines:?}"
        );
    }

    #[test]
    fn git_branch_reads_head_without_a_subprocess() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf-8");
        let repo = root.join("repo");
        let nested = repo.join("src/deep");
        std::fs::create_dir_all(repo.join(".git")).expect("git dir");
        std::fs::create_dir_all(&nested).expect("nested");
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feat/footer\n").expect("head");
        assert_eq!(git_branch(&nested).as_deref(), Some("feat/footer"));
        std::fs::write(
            repo.join(".git/HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .expect("detached");
        assert_eq!(git_branch(&repo).as_deref(), Some("0123456"));

        let worktree = root.join("worktree");
        let admin = root.join("admin/worktrees/one");
        std::fs::create_dir_all(&worktree).expect("worktree");
        std::fs::create_dir_all(&admin).expect("admin");
        std::fs::write(admin.join("HEAD"), "ref: refs/heads/side\n").expect("head");
        std::fs::write(worktree.join(".git"), format!("gitdir: {admin}\n")).expect("link");
        assert_eq!(git_branch(&worktree).as_deref(), Some("side"));
        std::fs::write(worktree.join(".git"), "gitdir: ../admin/worktrees/one\n")
            .expect("relative link");
        assert_eq!(git_branch(&worktree).as_deref(), Some("side"));

        let broken = root.join("broken");
        std::fs::create_dir_all(broken.join(".git")).expect("empty git dir");
        assert_eq!(git_branch(&broken), None, "no HEAD");
        std::fs::write(broken.join(".git/HEAD"), "garbage\n").expect("head");
        assert_eq!(git_branch(&broken), None, "unrecognised HEAD");
        let stray = root.join("stray");
        std::fs::create_dir_all(&stray).expect("stray");
        std::fs::write(stray.join(".git"), "not a link\n").expect("file");
        assert_eq!(git_branch(&stray), None, "a .git file without gitdir");
    }

    #[test]
    fn statusline_command_toggles_a_field() {
        let host = test_host();
        let listed = set_statusline(&host, None);
        assert_eq!(listed.lines().count(), StatusField::ALL.len(), "{listed}");
        assert!(listed.starts_with("model on\nmode on\n"), "{listed}");
        assert!(host.status_line(200).contains("auto"));
        assert_eq!(set_statusline(&host, Some("mode")), "mode off");
        assert!(set_statusline(&host, None).contains("mode off"));
        assert!(!host.status_line(200).contains("auto"), "mode hidden");
        assert_eq!(set_statusline(&host, Some("Mode")), "mode on");
        assert_eq!(
            lock_value(&host.statusline).as_slice(),
            StatusField::ALL.as_slice(),
            "back in its place"
        );
        assert!(host.status_line(200).contains("auto"));
        assert_eq!(
            set_statusline(&host, Some("retry")),
            "unknown status field `retry`; fields: model, mode, unsandboxed, context, queued, \
             agents, effort, net, branch, mcp, cost, tasks, workspace, session"
        );
    }

    /// A `shell` that fails for lack of network until the context grants it.
    struct NetworkShell;

    impl rune_tools::Tool for NetworkShell {
        fn name(&self) -> &'static str {
            "shell"
        }

        fn description(&self) -> &'static str {
            "Run a fixture command."
        }

        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn activity(&self) -> rune_tools::Activity {
            rune_tools::Activity::Execute
        }

        fn call(
            &self,
            _arguments: &serde_json::Value,
            context: &ExecutionContext,
        ) -> Result<ToolOutput> {
            Ok(if context.network {
                ToolOutput::success("ok")
            } else {
                ToolOutput::failure(format!(
                    "curl: (6) Could not resolve host: example.com\n{}",
                    rune_tools::shell::NETWORK_NOTICE
                ))
            })
        }
    }

    /// A host whose `shell` is [`NetworkShell`], with approval input attached.
    fn network_host() -> (SessionHost, mpsc::Receiver<ApprovalRequest>) {
        let mut host = test_host();
        host.registry
            .insert(Box::new(NetworkShell))
            .expect("register");
        let (requests, pending) = mpsc::channel();
        *host.approval_requests.lock().expect("approvals") = Some(requests);
        (host, pending)
    }

    #[test]
    fn a_network_failure_asks_once_and_reruns() {
        use std::sync::atomic::Ordering;
        let (host, pending) = network_host();
        let arguments = serde_json::json!({"command": "curl https://example.com"});
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| host.execute("shell", &arguments));
            let request = pending
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("the network question");
            assert_eq!(request.tool, "network");
            assert_eq!(request.target, "commands in this session");
            assert_eq!(request.reason, "the command failed without network access");
            assert!(!request.rememberable);
            assert_eq!(request.project_pattern, None);
            assert_eq!(
                request.header.as_deref(),
                Some("allow network access for commands in this session? y/n")
            );
            assert_eq!(
                approval_lines(&request, 80)[0],
                "allow network access for commands in this session? y/n"
            );
            request
                .answer
                .send(ApprovalOutcome::RunOnce.into())
                .expect("allow");
            let output = worker.join().expect("worker").expect("output");
            assert_eq!(output.text, "ok");
            assert!(!output.is_error);
        });
        assert!(host.network.load(Ordering::Relaxed));
        assert_eq!(
            host.take_updates(),
            ["Commands now have network access.".to_owned()]
        );
        // The choice reaches later commands of the session.
        let later = host.execute("shell", &arguments).expect("later");
        assert_eq!(later.text, "ok");
        // A later failure keeps its notice and asks nothing.
        set_network(&host, Some("off"));
        let refused = host.execute("shell", &arguments).expect("refused");
        assert!(
            refused.text.contains(rune_tools::shell::NETWORK_NOTICE),
            "{}",
            refused.text
        );
        assert!(pending.try_recv().is_err(), "asked a second time");
    }

    #[test]
    fn a_refused_network_question_keeps_the_first_output_and_offline_never_asks() {
        use std::sync::atomic::Ordering;
        let (host, pending) = network_host();
        let arguments = serde_json::json!({"command": "curl https://example.com"});
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| host.execute("shell", &arguments));
            let request = pending
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("the network question");
            request
                .answer
                .send(ApprovalOutcome::Deny.into())
                .expect("deny");
            let output = worker.join().expect("worker").expect("output");
            assert!(output.is_error);
            assert!(output.text.contains(rune_tools::shell::NETWORK_NOTICE));
        });
        assert!(!host.network.load(Ordering::Relaxed));
        assert!(host.take_updates().is_empty());
        let again = host.execute("shell", &arguments).expect("again");
        assert!(again.text.contains(rune_tools::shell::NETWORK_NOTICE));
        assert!(pending.try_recv().is_err(), "asked after a no");

        let (offline, pending) = network_host();
        lock_value(&offline.endpoint).offline = true;
        let output = offline.execute("shell", &arguments).expect("offline");
        assert!(output.text.contains(rune_tools::shell::NETWORK_NOTICE));
        assert!(pending.try_recv().is_err(), "asked while offline");

        let (detached, _) = network_host();
        *detached.approval_requests.lock().expect("approvals") = None;
        let output = detached.execute("shell", &arguments).expect("no input");
        assert!(output.text.contains(rune_tools::shell::NETWORK_NOTICE));
        assert!(!detached.network_asked.load(Ordering::Relaxed));
    }

    #[test]
    fn network_command_shows_and_switches_shell_network() {
        let host = test_host();
        assert_eq!(set_network(&host, None), "shell network: off");
        assert!(!host.context().network);
        let mut listed = test_host();
        listed.permission_settings.network_hosts = Some(vec!["npm".to_owned()]);
        assert_eq!(
            set_network(&listed, None),
            "shell network: off, except for npm"
        );
        assert_eq!(
            set_network(&host, Some("on")),
            "shell network: on for this session"
        );
        assert!(host.context().network, "the next call's context has it");
        assert_eq!(set_network(&host, None), "shell network: on");
        assert_eq!(
            set_network(&host, Some("off")),
            "shell network: off for this session"
        );
        assert_eq!(set_network(&host, Some("bogus")), "usage: /network on|off");
        assert!(!host.context().network);
    }

    #[test]
    fn a_spent_limit_refuses_the_next_request_until_it_is_raised() {
        let host = test_host();
        assert_eq!(
            set_budget(&host, Some("0.05")),
            "spend limit set to $0.050000; nothing spent yet"
        );
        assert!(host.check_spend().is_ok());
        let usage = rune_net::stream::Usage {
            billed_micros: Some(60_000),
            ..rune_net::stream::Usage::default()
        };
        host.charge(HelperKind::Main, "m", &usage, 1);
        let err = host.check_spend().expect_err("over the limit");
        assert_eq!(err.code(), ErrorCode::LimitExceeded);
        assert!(err.message().contains("$0.060000"), "{}", err.message());
        assert!(set_budget(&host, Some("1")).starts_with("spend limit set to $1.000000"));
        assert!(host.check_spend().is_ok());
        assert!(set_budget(&host, Some("lots")).contains("is not an amount"));
        assert_eq!(
            set_budget(&host, Some("off")),
            "spend limit removed; spent $0.060000"
        );
    }

    #[test]
    fn next_mode_never_enters_full_access() {
        use PermissionMode::{Ask, Auto, FullAccess};
        assert_eq!(next_mode(Ask, false), (Auto, false));
        assert_eq!(next_mode(Auto, false), (Auto, true));
        assert_eq!(next_mode(Auto, true), (Ask, false));
        assert_eq!(next_mode(Ask, true), (Ask, false));
        assert_eq!(next_mode(FullAccess, false), (Ask, false));
        assert_eq!(next_mode(FullAccess, true), (Ask, false));
        let mut state = (FullAccess, false);
        for _ in 0..6 {
            state = next_mode(state.0, state.1);
            assert_ne!(state.0, FullAccess);
        }
    }

    #[test]
    fn cycling_the_mode_tells_the_model() {
        let mut host = test_host();
        *host.mode.get_mut().expect("mode") = PermissionMode::Ask;
        assert_eq!(cycle_mode(&host), "mode: auto");
        assert_eq!(host.take_updates(), ["Permission mode is now auto."]);
        assert_eq!(cycle_mode(&host), "mode: plan");
        assert_eq!(host.mode(), PermissionMode::Auto);
        assert!(host.planning.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(
            host.take_updates(),
            ["Plan mode is on: only reads and plan updates run."]
        );
        assert_eq!(cycle_mode(&host), "mode: ask");
        assert!(!host.planning.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(
            host.take_updates(),
            [
                "Permission mode is now ask.",
                "Plan mode is off; changes and commands may run."
            ]
        );
    }

    #[test]
    fn prompt_marker_names_plan_without_colour() {
        let host = test_host();
        assert_eq!(prompt_marker(&host), "> ");
        host.planning
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(prompt_marker(&host), "plan > ");
        *lock_value(&host.theme) = Theme::dark();
        let coloured = prompt_marker(&host);
        assert_ne!(coloured, "plan > ");
        assert_eq!(rune_term::width::str_width(&coloured), 7);
        assert!(
            coloured.contains("plan") && coloured.contains("> "),
            "{coloured:?}"
        );
    }

    #[test]
    fn plan_mode_refuses_changes_whatever_the_permission_mode() {
        let mut host = test_host();
        *host.mode.get_mut().expect("mode") = PermissionMode::FullAccess;
        host.registry
            .insert(Box::new(rune_tools::WriteFile))
            .expect("write tool");
        host.registry
            .insert(Box::new(rune_tools::UpdatePlan))
            .expect("plan tool");
        host.planning
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let (write, reason) = Host::decide(&host, "write_file", Some("a.txt"));
        assert_eq!(write, Outcome::Deny);
        assert!(reason.contains("plan mode"), "{reason}");
        assert_eq!(Host::decide(&host, "shell", Some("ls")).0, Outcome::Deny);
        assert_eq!(
            Host::decide(&host, "read_file", Some("a.txt")).0,
            Outcome::Allow
        );
        assert_eq!(Host::decide(&host, "update_plan", None).0, Outcome::Allow);
        host.planning
            .store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            Host::decide(&host, "write_file", Some("a.txt")).0,
            Outcome::Allow
        );
    }

    fn panel_host(settings: Settings) -> SessionHost {
        let mut host = test_host();
        *host.user_rules.get_mut().expect("rules") = settings.user_rules.clone();
        host.permission_settings = settings;
        *host.rules.get_mut().expect("rules") =
            crate::permissions::validated(&host.rule_settings()).expect("rules");
        host
    }

    fn configured_rule(
        tool: &str,
        pattern: &str,
        decision: rune_core::config::RuleDecision,
    ) -> rune_core::config::ConfiguredRule {
        rune_core::config::ConfiguredRule {
            tool: tool.to_owned(),
            pattern: pattern.to_owned(),
            decision,
            workspace: None,
            saved: None,
        }
    }

    #[test]
    fn permissions_panel_lists_rules_with_sources() {
        use rune_core::config::RuleDecision;
        let empty = test_host();
        assert_eq!(
            set_permissions(&empty, None),
            "permission mode: auto\nsession grants:\n  (none)\nsaved rules:\n  (none)"
        );

        let settings = Settings {
            user_config_path: Some(Utf8PathBuf::from("/home/u/config.toml")),
            workspace: Some(Utf8PathBuf::from("/work/app")),
            user_rules: vec![
                configured_rule("shell", "rm *", RuleDecision::Deny),
                rune_core::config::ConfiguredRule {
                    workspace: Some(Utf8PathBuf::from("/work/app")),
                    saved: Some("2026-11-10".to_owned()),
                    ..configured_rule("shell", "docker ps*", RuleDecision::Allow)
                },
                rune_core::config::ConfiguredRule {
                    workspace: Some(Utf8PathBuf::from("/work/other")),
                    ..configured_rule("shell", "make*", RuleDecision::Allow)
                },
            ],
            project_rules: vec![
                configured_rule("write_file", "migrations/*", RuleDecision::Ask),
                configured_rule("shell", "curl*", RuleDecision::Allow),
            ],
            ..Settings::default()
        };
        let host = panel_host(settings);
        host.grants
            .lock()
            .expect("grants")
            .insert(SessionGrant::literal("shell", "npm run e2e"));
        assert_eq!(
            set_permissions(&host, None),
            "permission mode: auto\n\
             session grants:\n  shell npm run e2e\n\
             saved rules:\n\
             \x20 1. deny shell \"rm *\"  (user file)\n\
             \x20 2. allow shell \"docker ps*\"  (saved 2026-11-10, this project)\n\
             \x20 3. ask write_file \"migrations/*\"  (project file)"
        );
    }

    #[test]
    fn deleting_a_saved_rule_rewrites_only_its_block() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
        let config = root.join("config.toml");
        let head = "# rules\ntheme = \"dark\"\n\n[[permission.rules]]\n# no rm\ntool = \"shell\"\nmatch = \"rm *\"\ndecision = \"deny\"\n\n";
        let saved = "[[permission.rules]]\ntool = \"shell\"\nmatch = \"docker ps*\"\ndecision = \"allow\"\nworkspace = \"/work/app\"\nsaved = \"2026-11-10\"\n\n";
        let tail = "[limits]\nmax_agent_steps = 40\n";
        rune_core::paths::write_private(&config, &format!("{head}{saved}{tail}")).expect("config");
        let mut settings = rune_core::config::load(
            None,
            Some(&config),
            &rune_core::config::EnvironmentOverrides::default(),
        );
        assert_eq!(settings.user_rules.len(), 2, "{:?}", settings.diagnostics);
        settings.workspace = Some(Utf8PathBuf::from("/work/app"));
        let host = panel_host(settings);
        assert_eq!(host.decide("shell", Some("docker ps")).0, Outcome::Allow);

        assert_eq!(
            set_permissions(&host, Some("delete 2")),
            "deleted rule 2: allow shell \"docker ps*\""
        );
        assert_eq!(
            std::fs::read_to_string(&config).expect("read"),
            format!("{head}{tail}")
        );
        assert_eq!(host.decide("shell", Some("docker ps")).0, Outcome::Ask);
        // A rebuild for another mode keeps the deletion and the other rule.
        set_permissions(&host, Some("auto"));
        assert_eq!(host.decide("shell", Some("docker ps")).0, Outcome::Ask);
        assert_eq!(host.decide("shell", Some("rm -rf x")).0, Outcome::Deny);
        assert!(
            set_permissions(&host, None)
                .ends_with("saved rules:\n  1. deny shell \"rm *\"  (user file)")
        );
        assert_eq!(
            set_permissions(&host, Some("delete 5")),
            "`5` is not a saved rule number; /permissions lists them"
        );

        // A rule written another way is not rewritten.
        let inline = "permission = { rules = [{ tool = \"shell\", match = \"rm *\", decision = \"deny\" }] }\n";
        rune_core::paths::write_private(&config, inline).expect("config");
        let mut settings = rune_core::config::load(
            None,
            Some(&config),
            &rune_core::config::EnvironmentOverrides::default(),
        );
        settings.workspace = Some(Utf8PathBuf::from("/work/app"));
        let host = panel_host(settings);
        assert_eq!(
            set_permissions(&host, Some("delete 1")),
            format!("rule 1 is not in a [[permission.rules]] block of {config}; remove it by hand")
        );
        assert_eq!(std::fs::read_to_string(&config).expect("read"), inline);
        assert_eq!(host.decide("shell", Some("rm -rf x")).0, Outcome::Deny);
    }

    #[test]
    fn project_rules_cannot_be_deleted_here() {
        let settings = Settings {
            workspace: Some(Utf8PathBuf::from("/work/app")),
            project_rules: vec![configured_rule(
                "shell",
                "rm *",
                rune_core::config::RuleDecision::Deny,
            )],
            ..Settings::default()
        };
        let host = panel_host(settings);
        assert_eq!(
            set_permissions(&host, Some("delete 1")),
            format!(
                "rule 1 comes from {} in the repository; edit that file",
                Utf8Path::new("/work/app").join(".rune.toml")
            )
        );
        assert_eq!(host.decide("shell", Some("rm -rf x")).0, Outcome::Deny);
    }

    #[test]
    fn permissions_switch_the_mode_and_rules_and_forget_grants_when_narrowed() {
        let host = test_host();
        assert!(set_permissions(&host, None).starts_with("permission mode: auto\n"));
        // Auto allows a routine test command; ask leaves it to the mode default.
        let (before, _) = host.decide("shell", Some("cargo test"));
        assert_eq!(before, Outcome::Allow);
        ApprovalOutcome::RememberForSession.apply(
            &mut host.grants.lock().expect("grants"),
            &rune_policy::approval::Scope::new("shell", "npm run e2e"),
        );
        assert_eq!(
            set_permissions(&host, Some("ask")),
            "permissions set to ask for the calls that follow"
        );
        assert_eq!(host.mode(), PermissionMode::Ask);
        let (after, _) = turn::decide_call_in_workspace(
            &lock_rules(&host.rules),
            host.mode(),
            "shell",
            Some("cargo test"),
            host.context.workspace(),
        );
        assert_ne!(after, Outcome::Allow);
        assert!(
            !host
                .grants
                .lock()
                .expect("grants")
                .allows("shell", "npm run e2e")
        );
        assert!(set_permissions(&host, Some("sideways")).contains("not a permission mode"));
        assert_eq!(host.mode(), PermissionMode::Ask);
        set_permissions(&host, Some("yolo"));
        assert_eq!(host.mode(), PermissionMode::FullAccess);
    }

    #[test]
    fn effort_lists_the_models_levels() {
        let host = test_host();
        "claude-sonnet-4-6".clone_into(&mut lock_model(&host.model));
        assert_eq!(
            set_effort(&host, None),
            "effort is auto; claude-sonnet-4-6 accepts auto, none, low, medium, high, max"
        );
        assert_eq!(
            set_effort(&host, Some("xhigh")),
            "effort set to max for the requests that follow (xhigh is not accepted by claude-sonnet-4-6)"
        );
        assert_eq!(Host::effort(&host), Effort::Max);
        assert!(
            host.effort_noticed
                .lock()
                .expect("noticed")
                .contains(&("claude-sonnet-4-6".to_owned(), "xhigh"))
        );
    }

    #[test]
    fn the_effort_key_steps_through_the_models_levels_and_wraps() {
        let host = test_host();
        "claude-sonnet-4-6".clone_into(&mut lock_model(&host.model));
        let mut seen = Vec::new();
        for _ in 0..7 {
            seen.push(cycle_effort(&host));
        }
        assert_eq!(
            seen,
            [
                "effort: none",
                "effort: low",
                "effort: medium",
                "effort: high",
                "effort: max",
                "effort: auto",
                "effort: none",
            ]
        );
        assert_eq!(Host::effort(&host), Effort::None);
    }

    #[test]
    fn the_model_key_toggles_between_the_two_newest_models() {
        let host = test_host();
        assert_eq!(cycle_model(&host), NO_MODEL_TO_CYCLE);
        assert_eq!(host.model_name(), "test");
        host.set_model("deepseek-v4.1-flash", None, None);
        host.set_model("glm-4.6", None, None);
        // Newest first: glm-4.6, deepseek-v4.1-flash, test.
        assert_eq!(cycle_model(&host), "model: deepseek-v4.1-flash");
        // Switching made it the newest, so the key goes back.
        assert_eq!(cycle_model(&host), "model: glm-4.6");
        assert_eq!(
            *lock_value(&host.recent_models),
            ["glm-4.6", "deepseek-v4.1-flash", "test"]
        );
        host.set_model("a", None, None);
        assert_eq!(
            lock_value(&host.recent_models).len(),
            RECENT_MODELS,
            "the list stays short"
        );
    }

    #[test]
    fn the_model_key_follows_the_configured_list_in_order() {
        let mut host = test_host();
        host.permission_settings.model_cycle =
            vec!["small".to_owned(), "medium".to_owned(), "large".to_owned()];
        // The current model is not listed, so the key starts at the top.
        assert_eq!(cycle_model(&host), "model: small");
        assert_eq!(cycle_model(&host), "model: medium");
        assert_eq!(cycle_model(&host), "model: large");
        assert_eq!(cycle_model(&host), "model: small");
        host.permission_settings.model_cycle = vec!["small".to_owned()];
        assert_eq!(cycle_model(&host), NO_MODEL_TO_CYCLE);
    }

    #[test]
    fn effort_is_shown_and_set_only_to_a_level_the_dialect_accepts() {
        let host = test_host();
        assert!(set_effort(&host, None).starts_with("effort is auto"));
        // The test host speaks Chat Completions, which accepts the named levels.
        assert_eq!(
            set_effort(&host, Some("high")),
            "effort set to high for the requests that follow"
        );
        assert_eq!(Host::effort(&host), Effort::High);
        assert!(set_effort(&host, Some("extreme")).contains("is not an effort"));
        assert_eq!(Host::effort(&host), Effort::High);
    }

    #[test]
    fn an_action_that_cannot_be_remembered_runs_only_after_enter_confirms_it() {
        use rune_term::input::ChoiceKey;
        let request = ApprovalRequest {
            tool: "shell".to_owned(),
            target: "rm -rf build".to_owned(),
            reason: "no rule allows it".to_owned(),
            rememberable: false,
            project_pattern: None,
            preview: Vec::new(),
            header: None,
            cwd: None,
            answer: mpsc::sync_channel(1).0,
        };
        let mut menu = ApprovalMenu::for_request(&request);
        assert!(menu.confirm);
        assert!(menu.hint().starts_with("y then enter runs it"));
        let mut armed = false;
        let yes = ChoiceKey::Bound("approve_once");
        let enter = ChoiceKey::Action(KeyAction::Submit);
        // A held Enter approves nothing, and a held y only arms.
        for key in [enter, enter, yes, yes, yes] {
            assert_eq!(
                confirmed_key(&mut armed, key, &mut menu),
                ApprovalStep::Stay
            );
        }
        assert!(armed);
        assert_eq!(
            confirmed_key(&mut armed, enter, &mut menu),
            ApprovalStep::Answer(ApprovalOutcome::RunOnce)
        );
        // Any other key while armed acts as usual and disarms.
        let mut armed = false;
        let _ = confirmed_key(&mut armed, yes, &mut menu);
        assert_eq!(
            confirmed_key(&mut armed, ChoiceKey::Bound("deny"), &mut menu),
            ApprovalStep::Answer(ApprovalOutcome::Deny)
        );
        assert!(!armed);
    }

    #[test]
    fn only_actions_that_can_be_undone_may_be_remembered() {
        assert!(rememberable("shell", "npm run e2e"));
        assert!(rememberable("write_file", "../outside/notes.txt"));
        assert!(!rememberable("shell", "rm -rf build"));
        assert!(!rememberable("shell", "git push --force"));
        // A destructive command later in the line, or in a script the line
        // hands a shell, is read as well.
        assert!(!rememberable("shell", "ls; rm -rf build"));
        assert!(!rememberable("shell", "cargo test && git push"));
        assert!(!rememberable("shell", "echo ok | sh -c 'rm -rf build'"));
        assert!(rememberable("shell", "cargo build && cargo test"));
        // Writing a file with a redirection can be remembered, so its approval
        // takes one key; the Unix approval test relies on this.
        assert!(rememberable(
            "shell",
            "printf AUDIT_SHELL_OK; printf x >> shell-ran"
        ));
        assert!(!rememberable(
            "shell",
            "Get-ChildItem; Remove-Item -Recurse build"
        ));
        assert!(!rememberable("web_fetch_private", "http://10.0.0.1"));
    }

    #[test]
    fn an_edit_awaiting_approval_shows_the_lines_it_would_change() {
        let mut host = test_host();
        host.rules
            .get_mut()
            .expect("rules")
            .push(rune_policy::rules::Rule::ask(
                "edit_file",
                "*",
                rune_policy::decision::Layer::Session,
            ));
        let (sender, requests) = mpsc::channel::<ApprovalRequest>();
        *host.approval_requests.lock().expect("slot") = Some(sender);
        let answerer = std::thread::spawn(move || {
            let request = requests
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("the edit asks");
            let lines = approval_lines(&request, 80).join("\n");
            request
                .answer
                .send(ApprovalOutcome::Deny.into())
                .expect("answer");
            lines
        });
        let arguments = serde_json::json!({
            "path": "src/lib.rs",
            "edits": [{"old_string": "a\nold\nb", "new_string": "a\nnew\nb"}],
        });
        let (outcome, _) =
            Host::decide_with_arguments(&host, "edit_file", Some("src/lib.rs"), &arguments);
        assert_eq!(outcome, Outcome::Deny);
        let lines = answerer.join().expect("answered");
        assert!(lines.contains("    - old"), "{lines}");
        assert!(lines.contains("    + new"), "{lines}");
        // Shared lines are context, and the snippet's own numbers are not shown.
        assert!(lines.contains("\n      a\n"), "{lines}");
        assert!(!lines.contains("1 1"), "{lines}");
        assert!(host.approval_preview.lock().expect("slot").is_empty());
    }

    #[test]
    fn a_remembered_approval_covers_the_same_action_and_nothing_else() {
        let host = test_host();
        let (sender, requests) = mpsc::channel::<ApprovalRequest>();
        *host.approval_requests.lock().expect("slot") = Some(sender);
        let answerer = std::thread::spawn(move || {
            let request = requests.recv().expect("one request");
            assert!(request.rememberable);
            request
                .answer
                .send(ApprovalOutcome::RememberForSession.into())
                .expect("answer");
        });
        let (outcome, _) = host.request_approval("shell", "npm run e2e", "asked".to_owned());
        assert_eq!(outcome, Outcome::Allow);
        answerer.join().expect("answered");

        // With no way left to ask, only the grant can allow anything.
        *host.approval_requests.lock().expect("slot") = None;
        let (again, reason) = host.request_approval("shell", "npm run e2e", "asked".to_owned());
        assert_eq!(again, Outcome::Allow);
        assert!(
            reason.contains("approved earlier in this session"),
            "{reason}"
        );
        let (other, _) = host.request_approval("shell", "npm run e2e -- --all", "asked".to_owned());
        assert_eq!(other, Outcome::Ask);
    }

    fn summary_call(
        name: &str,
        arguments: &serde_json::Value,
        output: ToolOutput,
    ) -> turn::CallResult {
        turn::CallResult {
            call: turn::PreparedCall {
                id: name.to_owned(),
                name: name.to_owned(),
                arguments: arguments.to_string(),
            },
            output,
            executed: true,
        }
    }

    fn summary_outcome(calls: Vec<turn::CallResult>) -> turn::TurnOutcome {
        turn::TurnOutcome {
            error: None,
            judge: None,
            stop_reason: StopReason::Completed,
            text: String::new(),
            answer: String::new(),
            narration: Vec::new(),
            reasoning: String::new(),
            usage: rune_net::stream::Usage::default(),
            last_request: rune_net::stream::Usage::default(),
            steps: 1,
            verification: turn::Verification::NotApplicable,
            checks: rune_agent::verify::CheckSummary::default(),
            calls,
            repairs: Vec::new(),
            repaired_calls: 0,
        }
    }

    fn test_run(counts: &str) -> turn::CallResult {
        summary_call(
            "shell",
            &serde_json::json!({"command": "cargo test"}),
            ToolOutput::success(format!("[tests: {counts}]\nok\n[exited with status 0]")),
        )
    }

    #[test]
    fn the_summary_lists_files_with_line_counts() {
        let edit = summary_call(
            "edit_file",
            &serde_json::json!({"path": "src/a.rs"}),
            ToolOutput::success("Edited `src/a.rs` (1 replacement, +3 -1, lines 4-6)"),
        );
        let write = summary_call(
            "write_file",
            &serde_json::json!({"path": "src/a.rs"}),
            ToolOutput::success("Wrote `src/a.rs` (+2 -2, lines 1-2)"),
        );
        let created = summary_call(
            "write_file",
            &serde_json::json!({"path": "src/b.rs"}),
            ToolOutput::success("Wrote `src/b.rs` (new file, 10 lines, lines 1-10)"),
        );
        let failed = summary_call(
            "edit_file",
            &serde_json::json!({"path": "src/c.rs"}),
            ToolOutput::failure("no match for the old text (+9 -9)"),
        );
        let patch = summary_call(
            "apply_patch",
            &serde_json::json!({
                "input": "*** Begin Patch\n*** Update File: src/d.rs\n@@\n-x\n+y\n*** End Patch"
            }),
            ToolOutput::success("Updated 1 file:\nM src/d.rs (+1 -1)"),
        );
        // An edit then a write of the same file is one file, counts summed.
        let outcome = summary_outcome(vec![edit.clone(), write]);
        assert_eq!(
            turn_summary(&outcome, None, None, None, 120, false).as_deref(),
            Some("1 file +5 -3")
        );
        let outcome = summary_outcome(vec![edit, created, failed, patch]);
        assert_eq!(
            turn_summary(&outcome, None, None, None, 120, false).as_deref(),
            Some("3 files +14 -2")
        );
        let unchanged = summary_call(
            "edit_file",
            &serde_json::json!({"path": "src/a.rs"}),
            ToolOutput::success("Edited `src/a.rs` (+0 -0, no textual change)"),
        );
        assert_eq!(
            turn_summary(
                &summary_outcome(vec![unchanged]),
                None,
                None,
                None,
                120,
                false
            )
            .as_deref(),
            Some("1 file")
        );
    }

    #[test]
    fn the_summary_reports_the_last_test_run_and_the_run_count() {
        let outcome = summary_outcome(vec![test_run("3 passed, 1 failed")]);
        assert_eq!(
            turn_summary(&outcome, None, None, None, 120, false).as_deref(),
            Some("tests 3/4 passed")
        );
        let mut failing = test_run("10 passed, 2 failed");
        failing.output.is_error = true;
        let outcome = summary_outcome(vec![
            failing,
            summary_call(
                "shell",
                &serde_json::json!({"command": "ls"}),
                ToolOutput::success("a\n[exited with status 0]"),
            ),
            test_run("12 passed"),
        ]);
        assert_eq!(
            turn_summary(&outcome, None, None, None, 120, false).as_deref(),
            Some("tests 12/12 passed (2 runs)")
        );
    }

    #[test]
    fn a_turns_proof_stands_in_its_colour_and_fits_the_width() {
        let host = test_host();
        let width = usize::from(host.width());
        let long = format!("not verified: `{}` failed", "x".repeat(300));
        for (verdict, slot) in [
            (turn::Verification::Verified, Slot::Dim),
            (turn::Verification::Partial, Slot::Warning),
            (turn::Verification::Unverified, Slot::Warning),
            (turn::Verification::Failed, Slot::Error),
        ] {
            let row = host.proof_row(&long, verdict);
            assert!(
                row.starts_with(&format!(
                    "{}  not verified",
                    host.theme().sgr(slot, host.depth)
                )),
                "{row:?}"
            );
            assert_eq!(rune_term::width::str_width(&row), width);
        }
    }

    #[test]
    fn the_summary_shows_saved_tokens_only_above_five_thousand() {
        let cut = |bytes: usize| {
            let mut output = ToolOutput::success("short");
            output.full_text = Some(format!("short{}", "x".repeat(bytes)));
            summary_call("read_file", &serde_json::json!({"path": "a"}), output)
        };
        let with_usage = |calls| turn::TurnOutcome {
            usage: rune_net::stream::Usage {
                output_tokens: Some(10),
                ..rune_net::stream::Usage::default()
            },
            ..summary_outcome(calls)
        };
        let outcome = with_usage(vec![cut(4 * 4_999)]);
        assert_eq!(
            turn_summary(&outcome, None, None, None, 120, false).as_deref(),
            Some("10 out")
        );
        let outcome = with_usage(vec![cut(4 * 3_000), cut(4 * 3_400)]);
        assert_eq!(
            turn_summary(&outcome, None, None, None, 120, false).as_deref(),
            Some("10 out \u{b7} saved 6.4k")
        );
    }

    #[test]
    fn the_summary_drops_low_priority_segments_when_narrow() {
        let outcome = turn::TurnOutcome {
            verification: turn::Verification::Verified,
            usage: rune_net::stream::Usage {
                input_tokens: Some(18_200),
                output_tokens: Some(1_100),
                cache_read_tokens: Some(15_288),
                ..rune_net::stream::Usage::default()
            },
            ..summary_outcome(vec![
                summary_call(
                    "edit_file",
                    &serde_json::json!({"path": "src/a.rs"}),
                    ToolOutput::success("Edited `src/a.rs` (+3 -1, lines 4-6)"),
                ),
                test_run("12 passed"),
            ])
        };
        let row = |width: usize| {
            turn_summary(
                &outcome,
                Some(std::time::Duration::from_secs(42)),
                Some(4_000),
                Some((3, 5)),
                width,
                false,
            )
        };
        assert_eq!(
            row(120).as_deref(),
            Some(
                "1 file +3 -1 \u{b7} tests 12/12 passed \u{b7} 18.2k in (84% cached) \u{b7} 1.1k out \u{b7} $0.004000 \u{b7} 42.0s \u{b7} plan 3/5"
            )
        );
        assert_eq!(
            row(60).as_deref(),
            Some("1 file +3 -1 \u{b7} tests 12/12 passed \u{b7} $0.004000 \u{b7} 42.0s")
        );
        assert_eq!(
            row(40).as_deref(),
            Some("1 file +3 -1 \u{b7} tests 12/12 passed")
        );
        assert_eq!(row(20).as_deref(), Some("1 file +3 -1"));
        // With usage alone the row is tokens and time.
        let usage_only = turn::TurnOutcome {
            calls: Vec::new(),
            verification: turn::Verification::NotApplicable,
            ..outcome.clone()
        };
        assert_eq!(
            turn_summary(
                &usage_only,
                Some(std::time::Duration::from_millis(3_400)),
                None,
                None,
                40,
                true,
            )
            .as_deref(),
            Some("18.2k in (84% cached), 1.1k out, 3.4s")
        );
    }

    #[test]
    fn a_turn_summary_counts_every_file_a_patch_changed() {
        let patch = turn::CallResult {
            call: turn::PreparedCall {
                id: "p".to_owned(),
                name: "apply_patch".to_owned(),
                arguments: serde_json::json!({
                    "input": "*** Begin Patch\n*** Add File: a.rs\n+x\n*** Delete File: b.rs\n*** End Patch"
                })
                .to_string(),
            },
            output: ToolOutput::success("Updated 2 files:\nA a.rs (+1)\nD b.rs"),
            executed: true,
        };
        let outcome = turn::TurnOutcome {
            error: None,
            judge: None,
            stop_reason: StopReason::Completed,
            text: String::new(),
            answer: String::new(),
            narration: Vec::new(),
            reasoning: String::new(),
            usage: rune_net::stream::Usage::default(),
            last_request: rune_net::stream::Usage::default(),
            steps: 1,
            verification: turn::Verification::NotApplicable,
            checks: rune_agent::verify::CheckSummary::default(),
            calls: vec![patch],
            repairs: Vec::new(),
            repaired_calls: 0,
        };
        let summary = turn_summary(&outcome, None, None, None, 120, true).expect("summary");
        assert_eq!(summary, "2 files +1 -0");
    }

    #[test]
    fn a_turn_summary_shows_plan_progress() {
        let outcome = turn::TurnOutcome {
            error: None,
            judge: None,
            stop_reason: StopReason::Completed,
            text: String::new(),
            answer: String::new(),
            narration: Vec::new(),
            reasoning: String::new(),
            usage: rune_net::stream::Usage {
                output_tokens: Some(10),
                ..rune_net::stream::Usage::default()
            },
            last_request: rune_net::stream::Usage::default(),
            steps: 1,
            verification: turn::Verification::NotApplicable,
            checks: rune_agent::verify::CheckSummary::default(),
            calls: Vec::new(),
            repairs: Vec::new(),
            repaired_calls: 0,
        };
        assert_eq!(
            turn_summary(&outcome, None, None, Some((1, 3)), 120, true).expect("summary"),
            "10 out, plan 1/3"
        );
        assert_eq!(plan_progress(&History::new()), None);
    }

    #[test]
    fn a_turn_summary_names_calls_changes_tokens_and_time() {
        let edit = turn::CallResult {
            call: turn::PreparedCall {
                id: "e".to_owned(),
                name: "edit_file".to_owned(),
                arguments: r#"{"path":"a.rs"}"#.to_owned(),
            },
            output: ToolOutput::success("Edited `a.rs` (1 replacement)"),
            executed: true,
        };
        let outcome = turn::TurnOutcome {
            error: None,
            judge: None,
            stop_reason: StopReason::Completed,
            text: String::new(),
            answer: String::new(),
            narration: Vec::new(),
            reasoning: String::new(),
            usage: rune_net::stream::Usage {
                input_tokens: Some(12_000),
                output_tokens: Some(640),
                cache_read_tokens: Some(9_000),
                ..rune_net::stream::Usage::default()
            },
            last_request: rune_net::stream::Usage::default(),
            steps: 2,
            verification: turn::Verification::NotApplicable,
            checks: rune_agent::verify::CheckSummary::default(),
            calls: vec![edit.clone(), edit],
            repairs: Vec::new(),
            repaired_calls: 0,
        };
        let summary = turn_summary(
            &outcome,
            Some(std::time::Duration::from_millis(9_400)),
            Some(1_523),
            None,
            120,
            true,
        )
        .expect("summary");
        assert_eq!(
            summary,
            "1 file, 12.0k in (75% cached), 640 out, $0.001523, 9.4s"
        );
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

    /// Paths of a profile that holds nothing.
    fn test_paths() -> Paths {
        Paths::resolve(Some("/tmp"), None, None, None, Some("/tmp/s"))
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

    #[test]
    fn the_plan_block_has_at_most_five_rows() {
        use rune_tools::update_plan::{Status, Step};
        let plan = |statuses: &[Status]| rune_tools::PlanUpdate {
            version: 1,
            explanation: None,
            plan: statuses
                .iter()
                .enumerate()
                .map(|(at, status)| Step {
                    step: format!("step {at}"),
                    status: *status,
                })
                .collect(),
        };
        let short = plan(&[Status::Completed, Status::InProgress, Status::Pending]);
        let plain = |rows: Vec<String>| -> Vec<String> {
            rows.iter().map(|row| transcript::sanitize(row)).collect()
        };
        assert_eq!(
            plain(plan_rows(&short, 80, "", "", false)),
            ["  [x] step 0", "  [~] step 1", "  [ ] step 2"]
        );
        let mut statuses = vec![Status::Completed; 5];
        statuses.extend([Status::InProgress, Status::Pending, Status::Pending]);
        let long = plan(&statuses);
        assert_eq!(
            plain(plan_rows(&long, 80, "", "", false)),
            [
                "  [x] step 4",
                "  [~] step 5",
                "  [ ] step 6",
                "  [ ] step 7",
                "  \u{2026} 4 more steps",
            ]
        );
        // Nothing in progress: the window opens at the first pending step.
        let mut statuses = vec![Status::Completed; 2];
        statuses.extend([Status::Pending; 6]);
        let rows = plain(plan_rows(&plan(&statuses), 80, "", "", true));
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0], "  [ ] step 2");
        assert_eq!(rows[4], "  ... 4 more steps");
        // A step is cut to the width.
        let wide = rune_tools::PlanUpdate {
            version: 1,
            explanation: None,
            plan: vec![Step {
                step: "w".repeat(80),
                status: Status::Pending,
            }],
        };
        let rows = plan_rows(&wide, 30, "", "", false);
        assert_eq!(rune_term::width::str_width(&rows[0]), 30);
    }

    #[test]
    fn should_notify_rules() {
        let seconds = std::time::Duration::from_secs;
        assert!(should_notify(Tri::No, seconds(0)));
        assert!(should_notify(Tri::No, seconds(60)));
        assert!(!should_notify(Tri::Yes, seconds(0)));
        assert!(!should_notify(Tri::Yes, seconds(60)));
        assert!(!should_notify(Tri::Unknown, seconds(5)));
        assert!(!should_notify(Tri::Unknown, seconds(20)));
        assert!(should_notify(Tri::Unknown, seconds(25)));
    }

    #[test]
    fn waits_and_turn_ends_notify_only_when_the_user_is_away() {
        let mut host = test_host();
        host.notify_channel = Channel::Osc9;
        let bytes = capture_output(&host);
        let sent = || {
            String::from_utf8_lossy(&std::mem::take(&mut *bytes.lock().expect("bytes")))
                .into_owned()
        };
        let notices = |text: &str| text.matches("\u{1b}]9;").count();
        // No focus report has arrived, so only a turn past 20 seconds notifies.
        *host.turn_started.lock().expect("started") =
            std::time::Instant::now().checked_sub(std::time::Duration::from_secs(30));
        host.cancellation.cancel();
        let (answer, _response) = mpsc::sync_channel(1);
        let request = ApprovalRequest {
            tool: "shell".to_owned(),
            target: "printf SECRET_PROMPT".to_owned(),
            reason: "no rule allows it".to_owned(),
            rememberable: true,
            project_pattern: None,
            preview: Vec::new(),
            header: None,
            cwd: None,
            answer,
        };
        let mut reader = rune_term::input::KeyReader::line_mode();
        assert_eq!(
            collect_approval(&request, &host, &mut reader).outcome,
            ApprovalOutcome::Deny
        );
        let approval = sent();
        assert!(
            approval.contains("\u{1b}]9;rune: waiting for approval: shell\u{1b}\\"),
            "{approval:?}"
        );
        assert_eq!(notices(&approval), 1);
        assert!(
            !approval[approval.find("\u{1b}]9;").expect("notice")..]
                .split("\u{1b}\\")
                .next()
                .expect("body")
                .contains("SECRET_PROMPT")
        );
        let _ = collect_questions(&[fixture_question()], &host, &mut reader);
        let question = sent();
        assert!(
            question.contains("\u{1b}]9;rune: waiting for your answer\u{1b}\\"),
            "{question:?}"
        );
        let seconds = std::time::Duration::from_secs;
        host.notify_turn_end(Tri::Unknown, seconds(5), "finished");
        host.notify_turn_end(Tri::Yes, seconds(60), "finished");
        assert_eq!(sent(), "");
        host.notify_turn_end(Tri::No, seconds(0), "failed");
        assert_eq!(sent(), "\u{1b}]9;rune: failed in tmp\u{1b}\\");
        host.notify_channel = Channel::None;
        host.notify_turn_end(Tri::No, seconds(60), "finished");
        assert_eq!(sent(), "");
    }

    #[test]
    fn mention_needs_a_word_start() {
        assert_eq!(mention_at("@mai", 4), Some((0..4, "mai")));
        assert_eq!(mention_at("look at @mai", 12), Some((8..12, "mai")));
        assert_eq!(mention_at("look at @", 9), Some((8..9, "")));
        assert_eq!(mention_at("look\t@src/ma", 12), Some((5..12, "src/ma")));
        assert_eq!(mention_at("@src/main.rs next", 4), Some((0..12, "src")));
        assert_eq!(mention_at("mail a@b", 8), None);
        assert_eq!(mention_at("@src/main.rs ", 13), None);
        assert_eq!(mention_at("look", 4), None);
        assert_eq!(
            mentions("read @src/main.rs, a@b.c and @'my file.txt' @"),
            ["src/main.rs,", "my file.txt"]
        );
        assert_eq!(mention_text("src/main.rs"), "@src/main.rs ");
        assert_eq!(mention_text("my file.txt"), "@'my file.txt' ");
        assert_eq!(mention_text("src/"), "@src/");
    }

    #[test]
    fn choosing_a_directory_keeps_the_menu_open() {
        let mut host = test_host();
        host.files = crate::file_index::SharedIndex::from_paths(
            [
                "docs/",
                "docs/guide.md",
                "src/",
                "src/lib.rs",
                "src/main.rs",
            ]
            .map(str::to_owned)
            .to_vec(),
        );
        let mut reader = rune_term::input::KeyReader::line_mode();
        let mut selected = 0;
        let mut dismissed = None;
        reader.replace("look at @sr");
        let menu = Mentions::at(&host, reader.line(), reader.cursor_byte()).expect("menu");
        assert_eq!(
            menu.matches.as_deref(),
            Some(&["src/", "src/lib.rs", "src/main.rs"].map(str::to_owned)[..])
        );
        assert!(mention_key(
            KeyAction::Submit,
            &mut reader,
            &menu,
            &mut selected,
            &mut dismissed
        ));
        assert_eq!(reader.line(), "look at @src/");
        let menu = Mentions::at(&host, reader.line(), reader.cursor_byte()).expect("still open");
        assert_eq!(
            menu.matches.as_deref(),
            Some(&["src/lib.rs", "src/main.rs"].map(str::to_owned)[..])
        );
        assert!(mention_key(
            KeyAction::Down,
            &mut reader,
            &menu,
            &mut selected,
            &mut dismissed
        ));
        assert!(mention_key(
            KeyAction::Complete,
            &mut reader,
            &menu,
            &mut selected,
            &mut dismissed
        ));
        assert_eq!(reader.line(), "look at @src/main.rs ");
        assert!(Mentions::at(&host, reader.line(), reader.cursor_byte()).is_none());

        reader.replace("look at @zz");
        let menu = Mentions::at(&host, reader.line(), reader.cursor_byte()).expect("menu");
        let theme = Theme::no_color();
        assert_eq!(
            mention_rows(&menu, 0, &theme, ColorDepth::Ansi256, 8),
            ["  no file matches @zz"]
        );
        assert!(!mention_key(
            KeyAction::Submit,
            &mut reader,
            &menu,
            &mut selected,
            &mut dismissed
        ));
        assert!(mention_key(
            KeyAction::Escape,
            &mut reader,
            &menu,
            &mut selected,
            &mut dismissed
        ));
        assert_eq!(reader.line(), "look at @zz");
        assert_eq!(dismissed.as_deref(), Some("look at @zz"));

        host.files = crate::file_index::SharedIndex::default();
        let menu = Mentions::at(&host, "@a", 2).expect("menu");
        assert_eq!(
            mention_rows(&menu, 0, &theme, ColorDepth::Ansi256, 8),
            ["  indexing files..."]
        );
    }

    #[test]
    fn finished_file_tools_and_mentions_are_touched() {
        let host = test_host();
        for (name, arguments) in [
            ("read_file", r#"{"path":"/tmp/src/main.rs"}"#),
            ("edit_file", r#"{"path":"./docs/guide.md"}"#),
            ("grep_files", r#"{"path":"ignored.rs"}"#),
            ("write_file", r#"{"path":"/elsewhere/x.rs"}"#),
            (
                "apply_patch",
                r#"{"input":"*** Begin Patch\n*** Add File: notes.txt\n+hi\n*** End Patch\n"}"#,
            ),
        ] {
            host.touch_tool_paths(&turn::PreparedCall {
                id: "call".to_owned(),
                name: name.to_owned(),
                arguments: arguments.to_owned(),
            });
        }
        host.touch("../outside.rs");
        host.touch("src/");
        // `/tmp/src/main.rs` is inside the `/tmp` workspace only where a path
        // starting with `/` is absolute.
        let mut expected: std::collections::BTreeSet<String> =
            ["docs/guide.md", "notes.txt", "src/"]
                .map(str::to_owned)
                .into_iter()
                .collect();
        if cfg!(unix) {
            expected.insert("src/main.rs".to_owned());
        }
        assert_eq!(*lock_value(&host.touched), expected);
    }

    /// A host whose `subagent` tool starts real children against `base_url`.
    fn subagent_host(base_url: &str) -> SessionHost {
        let mut host = test_host();
        *lock_value(&host.endpoint) = Endpoint::new(base_url, "k");
        let bridge = crate::subagent::Bridge::new(
            rune_agent::Authority {
                mode: PermissionMode::Auto,
                rules: RuleSet::new(),
                workspace: host.context.workspace.clone(),
                roots: vec![host.context.workspace.clone()],
                tools: vec!["read_file".to_owned(), "subagent".to_owned()],
                mcp_view: None,
                generation: 0,
            },
            None,
        );
        host.registry
            .insert(bridge.registered())
            .expect("subagent tool");
        host.tools = host.registry.all_schemas();
        host.subagent = Some(bridge);
        lock_rules(&host.rules).push(rune_policy::rules::Rule::allow(
            "subagent",
            "*",
            rune_policy::decision::Layer::User,
        ));
        host
    }

    /// Waits until `ready` holds, failing the test after a few seconds.
    fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
        let started = std::time::Instant::now();
        while !ready() {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(20),
                "timed out: {what}"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn two_children_show_on_the_board_and_stopping_one_lets_the_other_finish() {
        use rune_testkit::scripted::{ScriptedCall, ScriptedProvider, Turn};
        let child_turn = |key: &str, text: &str, delay_ms: u64| Turn {
            text: Some(text.to_owned()),
            delay_ms,
            match_text: Some(key.to_owned()),
            ..Turn::default()
        };
        let provider = ScriptedProvider::start(vec![
            Turn {
                tool_calls: vec![
                    ScriptedCall {
                        id: "call_a".to_owned(),
                        name: "subagent".to_owned(),
                        arguments: serde_json::json!({"action": "run", "task": "SLOW-KEY scan"}),
                    },
                    ScriptedCall {
                        id: "call_b".to_owned(),
                        name: "subagent".to_owned(),
                        arguments: serde_json::json!({"action": "run", "task": "QUICK-KEY scan"}),
                    },
                ],
                ..Turn::default()
            },
            child_turn("QUICK-KEY", "quick findings", 0),
            child_turn("SLOW-KEY", "slow findings", 4_000),
            Turn::text("both reported"),
        ]);
        let host = subagent_host(&provider.base_url());
        let board = Arc::clone(host.agent_board().expect("board"));
        let mut history = History::new();
        history.push_user("look around");
        let outcome = std::thread::scope(|scope| {
            let turn = scope.spawn(|| turn::run_turn(&mut history, &host));
            wait_until("both children on the board", || board.rows().len() == 2);
            let rows = board.rows();
            let slow = rows
                .iter()
                .find(|row| row.task == "SLOW-KEY scan")
                .expect("slow child")
                .clone();
            let quick = rows
                .iter()
                .find(|row| row.task == "QUICK-KEY scan")
                .expect("quick child")
                .clone();
            // The slow child waits seconds for its reply, so it is still working.
            assert_eq!(slow.state, AgentState::Running);
            assert!(host.running_agents() >= 1);
            assert!(slow.name.starts_with("child-"), "{}", slow.name);
            assert!(quick.name.starts_with("child-"), "{}", quick.name);
            assert_ne!(slow.name, quick.name);
            wait_until("the quick child finished", || {
                board
                    .rows()
                    .iter()
                    .any(|row| row.seq == quick.seq && row.state == AgentState::Done)
            });
            assert!(board.stop(slow.seq));
            let stopped = std::time::Instant::now();
            let outcome = turn.join().expect("turn thread");
            // The stop reaches a request still waiting for its reply.
            assert!(
                stopped.elapsed() < std::time::Duration::from_secs(3),
                "{:?}",
                stopped.elapsed()
            );
            outcome
        })
        .expect("turn");
        assert_eq!(outcome.stop_reason, StopReason::Completed);
        assert_eq!(host.running_agents(), 0);
        let rows = board.rows();
        let state_of = |key: &str| {
            rows.iter()
                .find(|row| row.task.starts_with(key))
                .map(|row| row.state)
        };
        assert_eq!(state_of("QUICK-KEY"), Some(AgentState::Done));
        assert_eq!(state_of("SLOW-KEY"), Some(AgentState::Stopped));
        let quick = rows
            .iter()
            .find(|row| row.task.starts_with("QUICK"))
            .expect("row");
        let transcript: Vec<String> = board
            .transcript(quick.seq)
            .into_iter()
            .map(|entry| entry.text)
            .collect();
        assert!(
            transcript.iter().any(|text| text == "quick findings"),
            "{transcript:?}"
        );
        // The parent heard one result and one stop, and its own turn went on.
        let results: Vec<String> = history
            .turns()
            .iter()
            .flat_map(|turn| turn.parts.iter())
            .filter_map(|part| match part {
                rune_net::message::ContentPart::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect();
        assert!(
            results.iter().any(|text| text.contains("quick findings")),
            "{results:?}"
        );
        assert!(
            results
                .iter()
                .any(|text| text.contains("the user stopped child-")),
            "{results:?}"
        );
        // A new turn starts with only the children still working.
        host.clear_finished_agents();
        assert!(board.is_empty());
    }

    #[test]
    fn a_background_child_can_be_stopped_while_the_turn_and_the_others_go_on() {
        use rune_testkit::scripted::{ScriptedCall, ScriptedProvider, Turn};
        let background = |id: &str, task: &str| ScriptedCall {
            id: id.to_owned(),
            name: "subagent".to_owned(),
            arguments: serde_json::json!({"action": "run", "task": task, "background": true}),
        };
        let answer = |key: &str, text: &str, delay_ms: u64| Turn {
            text: Some(text.to_owned()),
            delay_ms,
            // Only the child's own request has its task unescaped.
            match_text: Some(format!(":\"{key}")),
            ..Turn::default()
        };
        let mut turns = vec![
            Turn {
                tool_calls: vec![
                    background("call_a", "SLOW-KEY scan"),
                    background("call_b", "QUICK-KEY scan"),
                ],
                ..Turn::default()
            },
            answer("QUICK-KEY", "quick findings", 0),
            answer("SLOW-KEY", "slow findings", 60_000),
        ];
        turns.extend((0..3).map(|_| Turn::text("nothing else to do")));
        let provider = ScriptedProvider::start(turns);
        let host = subagent_host(&provider.base_url());
        let board = Arc::clone(host.agent_board().expect("board"));
        let mut history = History::new();
        history.push_user("look around");
        let outcome = std::thread::scope(|scope| {
            let turn = scope.spawn(|| host.run_turn(&mut history));
            let slow = || {
                board
                    .rows()
                    .into_iter()
                    .find(|row| row.task.starts_with("SLOW"))
            };
            wait_until("the quick child finished", || {
                board.rows().iter().any(|row| row.state == AgentState::Done)
            });
            wait_until("the slow child is at work", || slow().is_some());
            // The parent has answered and waits for it.
            wait_until("the parent waits", || provider.request_count() >= 4);
            assert!(board.stop(slow().expect("row").seq));
            turn.join().expect("turn thread")
        })
        .expect("turn");
        assert_eq!(outcome.stop_reason, StopReason::Completed);
        assert_eq!(host.running_agents(), 0);
        let told: Vec<String> = history
            .turns()
            .iter()
            .map(rune_agent::history::Turn::text)
            .filter(|text| text.contains("<child_result"))
            .collect();
        assert_eq!(told.len(), 2, "{told:?}");
        assert!(told[0].contains("quick findings"), "{told:?}");
        assert!(told[1].contains("the user stopped child-"), "{told:?}");
        assert_eq!(
            outcome
                .calls
                .iter()
                .filter(|call| call.is_arrival())
                .count(),
            2
        );
    }

    #[test]
    fn a_child_approval_is_labelled_and_shown_as_waiting() {
        let mut host = test_host();
        let bridge = crate::subagent::Bridge::new(
            rune_agent::Authority {
                mode: PermissionMode::Auto,
                rules: RuleSet::new(),
                workspace: host.context.workspace.clone(),
                roots: vec![host.context.workspace.clone()],
                tools: vec!["subagent".to_owned()],
                mcp_view: None,
                generation: 0,
            },
            None,
        );
        let shared = Arc::clone(bridge.board());
        host.subagent = Some(bridge);
        shared.start(
            4,
            "explore-4",
            "look",
            Cancellation::new(),
            Arc::new(SteeringQueue::new(1)),
        );
        let (requests, pending) = mpsc::channel();
        *host.approval_requests.lock().expect("lock") = Some(requests);
        std::thread::scope(|scope| {
            let asked = scope.spawn(|| {
                rune_agent::acting::as_child(4, || {
                    host.request_approval("read_file", "/etc/hosts", "outside".to_owned())
                })
            });
            let request: ApprovalRequest = pending
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("request");
            assert_eq!(request.header.as_deref(), Some("agent explore-4 asks:"));
            assert_eq!(shared.rows()[0].state, AgentState::Approval);
            assert_eq!(
                approval_lines(&request, 80).first().map(String::as_str),
                Some("agent explore-4 asks:")
            );
            request
                .answer
                .send(ApprovalOutcome::RunOnce.into())
                .expect("answer");
            let (outcome, _) = asked.join().expect("thread");
            assert_eq!(outcome, Outcome::Allow);
            // A question of its own keeps it, behind the name of who asks.
            let asked = scope
                .spawn(|| rune_agent::acting::as_child(4, || host.ask_about_host("a.test:443")));
            let request: ApprovalRequest = pending
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("request");
            assert_eq!(
                request.header.as_deref(),
                Some("agent explore-4 asks: let the command reach this host?")
            );
            request
                .answer
                .send(ApprovalOutcome::RunOnce.into())
                .expect("answer");
            let answer = asked.join().expect("thread");
            assert_eq!(answer, rune_tools::hosts::HostAnswer::Once);
        });
        assert_eq!(shared.rows()[0].state, AgentState::Running);
        // The parent's own approvals carry no label.
        let (requests, pending) = mpsc::channel();
        *host.approval_requests.lock().expect("lock") = Some(requests);
        std::thread::scope(|scope| {
            let asked =
                scope.spawn(|| host.request_approval("read_file", "/etc/hosts", "x".to_owned()));
            let request: ApprovalRequest = pending
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("request");
            assert_eq!(request.header, None);
            request
                .answer
                .send(ApprovalOutcome::Deny.into())
                .expect("answer");
            let _ = asked.join().expect("thread");
        });
    }

    #[test]
    fn accessible_output_announces_children_instead_of_a_chip() {
        use rune_testkit::scripted::{ScriptedProvider, Turn};
        let provider = ScriptedProvider::start(vec![
            Turn::call(
                "call_a",
                "subagent",
                r#"{"action":"run","task":"find the parser\nthen stop"}"#,
            ),
            Turn {
                text: Some("in lex.rs".to_owned()),
                match_text: Some("find the parser".to_owned()),
                ..Turn::default()
            },
            Turn::text("done"),
        ]);
        let mut host = subagent_host(&provider.base_url());
        host.accessible = true;
        host.agent_board().expect("board").set_announce(true);
        let bytes = Arc::new(Mutex::new(Vec::new()));
        *host.screen.live_out.lock().expect("lock") =
            Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes)))));
        let mut history = History::new();
        history.push_user("look");
        turn::run_turn(&mut history, &host).expect("turn");
        let written = String::from_utf8_lossy(&bytes.lock().expect("lock")).into_owned();
        let lines: Vec<&str> = written.lines().collect();
        assert!(
            lines.contains(&"Notice: agent child-1 started: find the parser"),
            "{written}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("Notice: agent child-1 finished (")
                    && line.ends_with(" tokens)")),
            "{written}"
        );
        // No chip in accessible output, even while a child runs.
        let board = Arc::clone(host.agent_board().expect("board"));
        board.start(
            9,
            "child-9",
            "x",
            Cancellation::new(),
            Arc::new(SteeringQueue::new(1)),
        );
        assert_eq!(host.running_agents(), 1);
        assert_eq!(host.footer_agents(), 0);
        host.accessible = false;
        assert_eq!(host.footer_agents(), 1);
    }

    fn exited(text: String, code: i32) -> ToolOutput {
        let mut output = if code == 0 {
            ToolOutput::success(text)
        } else {
            ToolOutput::failure(text)
        };
        output.check = Some(rune_tools::contract::CheckRun {
            exit_code: Some(code),
            ..rune_tools::contract::CheckRun::default()
        });
        output
    }

    #[test]
    fn a_mention_suffix_names_a_line_range() {
        assert_eq!(
            split_line_range("src/a.rs#12"),
            ("src/a.rs", Some((12, Some(12))))
        );
        assert_eq!(
            split_line_range("src/a.rs#12-40"),
            ("src/a.rs", Some((12, Some(40))))
        );
        assert_eq!(
            split_line_range("src/a.rs#12-"),
            ("src/a.rs", Some((12, None)))
        );
        // Anything else is part of the path.
        for plain in ["src/a.rs", "notes#draft", "a#0", "a#5-2", "a#-3", "a#x-y"] {
            assert_eq!(split_line_range(plain), (plain, None), "{plain}");
        }
    }

    #[test]
    fn a_line_range_attaches_numbered_lines_from_the_workspace() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
        std::fs::create_dir(root.join("src")).expect("dir");
        let body = (1..=10).fold(String::new(), |mut text, n| {
            let _ = writeln!(text, "line {n}");
            text
        });
        std::fs::write(root.join("src/a.rs"), body).expect("file");

        let block = line_range_block(&root, "src/a.rs", (3, Some(4))).expect("block");
        assert_eq!(
            block,
            "The user attached lines 3 to 4 of src/a.rs:\n```\n    3  line 3\n    4  line 4\n```"
        );
        let open = line_range_block(&root, "src/a.rs", (9, None)).expect("to the end");
        assert!(
            open.contains("    9  line 9\n   10  line 10\n```"),
            "{open}"
        );
        let clamped = line_range_block(&root, "src/a.rs", (8, Some(99))).expect("clamped");
        assert!(
            clamped.starts_with("The user attached lines 8 to 10 of"),
            "{clamped}"
        );

        // Past the end, outside the workspace, or missing: nothing is attached.
        assert_eq!(line_range_block(&root, "src/a.rs", (11, None)), None);
        assert_eq!(line_range_block(&root, "../a.rs", (1, None)), None);
        assert_eq!(line_range_block(&root, "missing.rs", (1, None)), None);

        // A long range is cut, and the block says how to get the rest.
        let long = (1..=1_000).fold(String::new(), |mut text, n| {
            let _ = writeln!(text, "l{n}");
            text
        });
        std::fs::write(root.join("long.txt"), long).expect("long");
        let cut = line_range_block(&root, "long.txt", (1, None)).expect("cut");
        assert!(
            cut.starts_with("The user attached lines 1 to 400 of long.txt"),
            "{cut}"
        );
        assert!(
            cut.ends_with("(lines 401 to 1000 were left out; read the file for them)"),
            "{cut}"
        );
    }

    #[test]
    fn user_shell_blocks_prefix_the_next_prompt() {
        let host = test_host();
        assert_eq!(host.take_user_shell(), None);
        let first = exited("$ echo one\none\n[exited with status 0]\n".to_owned(), 0);
        let long = "x".repeat(5_000);
        let second = exited(format!("$ make\n{long}\n[exited with status 2]\n"), 2);
        lock_value(&host.user_shell).push(user_shell_block("echo one", &first));
        lock_value(&host.user_shell).push(user_shell_block("make", &second));

        let prefix = host.take_user_shell().expect("two blocks");
        assert_eq!(
            prefix,
            format!(
                "The user ran a command in the workspace:\n$ echo one\none\n[exit 0]\n\n\
                 The user ran a command in the workspace:\n$ make\n\
                 [... 904 bytes left out]\n{}\n[exit 2]",
                "x".repeat(USER_SHELL_TAIL_BYTES)
            )
        );
        assert_eq!(host.take_user_shell(), None, "a block rides on one prompt");
    }

    #[test]
    fn memory_line_appends_a_bullet() {
        let root = tempfile::tempdir().expect("tempdir");
        let workspace = Utf8PathBuf::from_path_buf(root.path().to_owned()).expect("utf8");
        let file = workspace.join("AGENTS.md");

        let written = append_memory_note(&workspace, "always use tabs").expect("created");
        assert_eq!(
            std::fs::read_to_string(&written).expect("read"),
            "# Notes\n\n- always use tabs\n"
        );

        std::fs::write(&file, "# Rules\n\nkeep it short").expect("write");
        append_memory_note(&workspace, "small commits").expect("appended");
        assert_eq!(
            std::fs::read_to_string(&file).expect("read"),
            "# Rules\n\nkeep it short\n- small commits\n"
        );

        append_memory_note(&workspace, "no emojis").expect("appended");
        assert_eq!(
            std::fs::read_to_string(&file).expect("read"),
            "# Rules\n\nkeep it short\n- small commits\n- no emojis\n"
        );

        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().expect("tempdir");
            let target = outside.path().join("AGENTS.md");
            std::fs::write(&target, "outside\n").expect("write");
            std::fs::remove_file(&file).expect("remove");
            std::os::unix::fs::symlink(&target, &file).expect("link");
            let err = append_memory_note(&workspace, "leak").expect_err("refused");
            assert_eq!(err.code(), ErrorCode::PathOutsideWorkspace);
            assert_eq!(std::fs::read_to_string(&target).expect("read"), "outside\n");
        }
    }

    #[test]
    fn mcp_panel_lists_state_and_disable_refuses_calls() {
        const SERVER: &str = r#"
import json, os, sys
log = open(os.environ["MCP_PANEL_LOG"], "a", buffering=1)
for line in sys.stdin:
    request = json.loads(line)
    log.write(request["method"] + "\n")
    if "id" not in request:
        continue
    if request["method"] == "initialize":
        result = {"protocolVersion": request["params"]["protocolVersion"], "capabilities": {"tools": {}}}
    elif request["method"] == "tools/list":
        schema = {"type": "object", "properties": {}}
        result = {"tools": [{"name": "search", "description": "Find", "inputSchema": schema},
                            {"name": "delete", "description": "Remove", "inputSchema": schema}]}
    else:
        result = {"content": [{"type": "text", "text": "done"}]}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
"#;
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("calls.log");
        let config = rune_context::mcp::ServerConfig::parse(&serde_json::json!({
            "name": "local",
            "transport": {
                "transport": "stdio",
                "command": [if cfg!(windows) { "python" } else { "python3" }, "-c", SERVER],
                "environment": {"MCP_PANEL_LOG": log.to_string_lossy()},
            },
        }))
        .expect("config");
        let client = Arc::new(McpClient::new(&BudgetSet::new()));
        client.connect_all(&[config]).expect("connect");
        let configured = |name: &str, source, state: Option<&str>| crate::mcp::Configured {
            name: name.to_owned(),
            source,
            state: state.map(str::to_owned),
        };
        let panel = Mutex::new(crate::mcp::Panel::new(
            Some(Arc::clone(&client)),
            vec![
                configured("local", "user", None),
                configured("off", "user", Some("disabled")),
                configured("remote", "project", Some("needs login")),
            ],
        ));
        assert_eq!(
            mcp_command(&panel, None),
            "local  connected  2 tools  (user)\n\
             off  disabled  0 tools  (user)\n\
             remote  needs login  0 tools  (project)"
        );
        let empty = Mutex::new(crate::mcp::Panel::new(None, Vec::new()));
        assert_eq!(mcp_command(&empty, None), "no MCP servers are configured");
        assert_eq!(
            mcp_command(&panel, Some("reconnect local")),
            "reconnected MCP server local"
        );
        assert!(mcp_command(&panel, Some("reconnect nothing")).contains("nothing"));
        assert_eq!(
            mcp_command(&panel, Some("disable local")),
            "MCP server local is disabled for this session"
        );
        assert!(mcp_command(&panel, None).starts_with("local  disabled  2 tools  (user)"));
        let before = std::fs::read_to_string(&log).expect("log");
        let context = ExecutionContext::new(Utf8PathBuf::from("/tmp"));
        let cancellation = Cancellation::new();
        let direct = crate::mcp::call_tool(
            &client,
            "mcp_local_search",
            &serde_json::json!({}),
            &cancellation,
            &context,
        )
        .expect("output");
        let directory = crate::mcp::ClientDirectory(Arc::clone(&client), cancellation);
        let deferred = rune_tools::mcp_tools::McpDirectory::call(
            &directory,
            "local",
            "search",
            &serde_json::json!({}),
            &context,
        )
        .expect("output");
        for output in [direct, deferred] {
            assert!(output.is_error);
            assert!(
                output
                    .text
                    .contains("MCP server local is disabled for this session"),
                "{}",
                output.text
            );
        }
        // Neither call reached the server.
        assert_eq!(std::fs::read_to_string(&log).expect("log"), before);
        assert!(!before.contains("tools/call"));
        client.shutdown();
    }

    mod viewer {
        use super::super::*;

        #[test]
        fn result_handles_are_found_in_tool_text() {
            let handle = "result-0123456789abcdef01234567";
            let text = format!(
                "read_file:\nhead\n\n[70000 bytes retained; read more with read_tool_result and handle {handle}]"
            );
            assert_eq!(
                result_handle(&text).map(|found| found.as_str().to_owned()),
                Some(handle.to_owned())
            );
            let later = format!("`{handle}` then result-ffffffffffffffffffffffff.");
            assert_eq!(
                result_handle(&later).map(|found| found.as_str().to_owned()),
                Some("result-ffffffffffffffffffffffff".to_owned())
            );
            for text in [
                "result-0123456789ABCDEF01234567",
                "result-0123456789abcdef0123456",
                "result-0123456789abcdef012345678",
                "xresult-0123456789abcdef01234567",
                "no handle here",
            ] {
                assert!(result_handle(text).is_none(), "{text}");
            }
        }

        #[test]
        fn new_rows_below_are_counted_when_not_following() {
            assert_eq!(follow_row(0, false), None);
            assert_eq!(follow_row(12, true), None);
            assert_eq!(
                follow_row(12, false).as_deref(),
                Some("12 new lines below, G to follow")
            );
        }

        #[test]
        fn viewer_expands_stored_results_and_marks_missing_ones() {
            let mut store = rune_tools::result_store::Store::new("session");
            let mut body = String::new();
            for row in 0..30_000 {
                let _ = writeln!(body, "row {row:05} {}", "y".repeat(40));
            }
            assert!(body.len() > VIEWER_RESULT_BYTES);
            let preview = store
                .spill("read_file", "call", body.clone(), false, 1024)
                .expect("spill");
            let entry = Entry::tool(format!("read_file:\n{}", preview.render()));
            let style = rune_term::diff::DiffStyle::plain();
            let transcript::Expansion::Text(text) =
                tool_expansion(&entry, Some(&store), &style, 80, false)
            else {
                panic!("a stored result expands to text");
            };
            assert!(text.starts_with(&body[..VIEWER_RESULT_BYTES - 1]));
            assert!(text.ends_with(&format!(
                "[{} more bytes in {}]",
                body.len() - VIEWER_RESULT_BYTES,
                preview.handle
            )));
            let empty = rune_tools::result_store::Store::new("session");
            let transcript::Expansion::Text(missing) =
                tool_expansion(&entry, Some(&empty), &style, 80, false)
            else {
                panic!("a missing result keeps its inline copy");
            };
            assert!(missing.starts_with("read_file:\n"));
            assert!(missing.ends_with("[full output no longer stored]"));
            assert_eq!(
                tool_expansion(&Entry::tool("shell: ok"), None, &style, 80, false),
                transcript::Expansion::Recorded
            );
        }

        #[test]
        fn viewer_expands_edits_to_their_diff() {
            let style = rune_term::diff::DiffStyle::plain();
            let edit = Entry::tool(
                r#"edit_file {"path":"a.rs","old_string":"one\ntwo","new_string":"one\nTWO"}"#,
            );
            let transcript::Expansion::Rows(rows) = tool_expansion(&edit, None, &style, 80, true)
            else {
                panic!("an edit expands to its diff");
            };
            let rows = rows.join("\n");
            assert!(rows.contains("- two") || rows.contains("-two"), "{rows}");
            assert!(rows.contains("TWO"), "{rows}");
            let patch = Entry::tool(
                r#"apply_patch {"input":"*** Begin Patch\n*** Update File: a.rs\n@@\n keep\n-old line\n+new line\n*** End Patch"}"#,
            );
            let transcript::Expansion::Rows(rows) = tool_expansion(&patch, None, &style, 80, true)
            else {
                panic!("a patch expands to its diff");
            };
            let rows = rows.join("\n");
            assert!(
                rows.contains("old line") && rows.contains("new line"),
                "{rows}"
            );
            assert!(!rows.contains("Begin Patch"), "{rows}");
        }

        #[test]
        fn viewer_pager_text_is_plain_and_fully_expanded() {
            let entries = vec![
                Entry::user("question"),
                Entry::reasoning("first thought\nsecond thought"),
                Entry::tool(format!("shell:\n{}", "z".repeat(150))),
                Entry::assistant("**answer**"),
            ];
            let text = pager_text(entries, None, false);
            assert!(text.contains("second thought"), "{text}");
            assert!(!text.contains('\u{1b}'), "{text:?}");
            assert!(text.lines().all(|line| line.chars().count() <= 100));
            assert!(!text.contains("tool 3"), "no viewer headers: {text}");
            assert!(text.contains("answer"));
        }
    }
}

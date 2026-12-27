//! The turn loop.
//!
//! Runs a conversation forward: build a request, stream the response, execute any
//! tool calls, and repeat until the model stops asking for tools or a bound is
//! reached. Every host interaction is a callback, so the loop itself owns no
//! product state and can be driven from the command line, from an editor, or
//! from a test.
//!
//! Two properties matter more than the rest:
//!
//! - A malformed tool call or a tool failure is information for the model, not
//!   an error that ends the turn. Only a policy denial, a cancellation, or an
//!   exhausted retry/objective budget or consecutive identical failure cap stops it.
//! - Finalization happens exactly once, so a session cannot record a turn twice.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::SortedSet;
use rune_core::budget::{BudgetSet, LimitName, window_result_bytes};
use rune_core::config::{Effort, PermissionMode};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::secrets;
use rune_net::compat::{EndpointCompat, ModelTraits};
use rune_net::fetch::Fetch;
use rune_net::message::{ContentPart, Message, ToolSpec};
use rune_net::provider::{Provider, RequestPlan, ToolChoice};
use rune_net::stream::{FinishReason, Usage};
use rune_net::transport::{self, Endpoint, StreamOutcome};
use rune_policy::decision::Outcome;
use rune_policy::rules::RuleSet;
use rune_tools::changes::Watcher;
use rune_tools::contract::{Activity, ExecutionContext, ToolOutput};
use rune_tools::hosts::HostAnswer;
use rune_tools::{Registry, Tool};

use crate::history::{History, Turn};
use crate::limit::LimitWait;
use crate::repair::{self, Resolved};
use crate::retry::{self, Decision, RetryPolicy, RetryState};
use crate::steering::{Boundary, Cancellation, SteeringQueue};
pub use crate::verify::Verification;
use crate::verify::{self, CheckSummary};
use crate::views::{self, Difference, Sight};

/// How a turn ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StopReason {
    /// The model finished naturally.
    Completed,
    /// The model stopped asking for tools at the step limit.
    StepLimit,
    /// The active objective exhausted its accounted token budget.
    ObjectiveBudget,
    /// The response hit the output token limit.
    OutputLimit,
    /// The model declined.
    Refused,
    /// The caller cancelled.
    Cancelled,
    /// A content filter stopped the response.
    ContentFilter,
    /// The provider failed in a way that could not be recovered.
    ProviderFailure,
    /// The model kept sending a call that failed, after it was refused twice.
    Stalled,
    /// The run reached its wall-clock limit.
    TimeLimit,
    /// The run reached its spending limit.
    SpendLimit,
}

impl StopReason {
    /// Returns the wire representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "end_turn",
            Self::StepLimit => "max_model_turns",
            Self::ObjectiveBudget => "objective_token_budget",
            Self::OutputLimit => "max_output_tokens",
            Self::Refused => "refused",
            Self::Cancelled => "cancelled",
            Self::ContentFilter => "content_filter",
            Self::ProviderFailure => "provider_error",
            Self::Stalled => "stalled",
            Self::TimeLimit => "time_limit",
            Self::SpendLimit => "spend_limit",
        }
    }

    /// Returns true when the turn produced an answer.
    #[must_use]
    pub const fn is_success(self) -> bool {
        matches!(self, Self::Completed | Self::StepLimit)
    }
}

/// One tool call the model asked for, after decoding.
#[derive(Clone, Debug)]
pub struct PreparedCall {
    /// Identifier assigned by the model.
    pub id: String,
    /// Tool name.
    pub name: String,
    /// Arguments as a JSON string, exactly as the model produced them unless
    /// the call was repaired.
    pub arguments: String,
}

/// A pre-tool hook's named refusal. Hooks can only narrow existing authority.
#[derive(Clone, Debug)]
pub struct HookVeto {
    /// User-defined hook name.
    pub name: String,
    /// Explanation sent to the model and reported in the denial event.
    pub reason: String,
}

/// What pre-tool hooks decided for a call.
#[derive(Clone, Debug)]
pub enum PreToolOutcome {
    /// The call may run.
    Allow,
    /// The call is refused.
    Veto(HookVeto),
    /// The call runs with new arguments, checked again by policy.
    Rewrite {
        /// Name of the hook that rewrote the call.
        hook: String,
        /// The new arguments as compact JSON.
        arguments: String,
    },
}

/// What post-tool hooks did to a result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PostToolEffect {
    /// Text added after the result.
    Append(String),
    /// Text that replaces the result.
    Replace(String),
}

impl PostToolEffect {
    /// Changes a result's text as the model will see it.
    pub fn apply(&self, output: &mut ToolOutput) {
        match self {
            Self::Append(text) => {
                output.text.push_str("\n\n[hook output]\n");
                output.text.push_str(text);
            }
            Self::Replace(text) => output.text.clone_from(text),
        }
    }
}

/// How a tool call was resolved.
#[derive(Clone, Debug)]
pub struct CallResult {
    /// The call.
    pub call: PreparedCall,
    /// What the tool returned, or an explanation of why it did not run.
    pub output: ToolOutput,
    /// Whether the call was allowed to run.
    pub executed: bool,
}

/// Work that ended after the call that started it had been answered.
#[derive(Clone, Debug)]
pub struct Arrival {
    /// The name the model knows it by.
    pub name: String,
    /// What came of it.
    pub output: ToolOutput,
}

/// Work that goes on beside the turn that started it.
pub trait LateWork {
    /// Whether some of it has ended and waits for [`Self::take`].
    fn ready(&self) -> bool;

    /// Takes in what has ended since, one record for each, whose output is what
    /// the model is told and says which files were changed. Called on the turn's
    /// thread before a request is built, when no tool runs, so files may be
    /// changed here.
    fn take(&self) -> Vec<Arrival>;

    /// Waits until some of it has ended, a message for this turn has come in or
    /// the turn was cancelled. False at once when nothing is running and nothing
    /// has ended.
    fn wait(&self) -> bool;
}

/// The arguments of the call an [`Arrival`] is recorded as in a turn's calls,
/// where it stands for the changes it made. The model never sent such a call.
const ARRIVED: &str = r#"{"action":"result"}"#;

impl CallResult {
    /// Whether this records work that ended later rather than a call the model
    /// made.
    #[must_use]
    pub fn is_arrival(&self) -> bool {
        self.call.arguments == ARRIVED
    }
}

/// Everything the loop reports as it runs.
#[derive(Clone, Debug)]
pub enum Event {
    /// A turn began.
    TurnStarted {
        /// Step index, starting at one.
        step: u32,
    },
    /// A retryable provider failure scheduled another request attempt.
    ProviderRetry {
        /// Step index, starting at one.
        step: u32,
        /// Next request attempt, counting the initial request as one.
        next_attempt: usize,
        /// Maximum requests allowed for this step.
        max_attempts: usize,
        /// Wait before the next attempt, including a provider Retry-After.
        delay: Duration,
        /// When the next attempt is sent: now plus `delay`.
        retry_at: std::time::SystemTime,
        /// What failed, as the failure kind's wire name, such as `rate_limited`.
        kind: &'static str,
    },
    /// A retried provider request succeeded, before any tool decisions begin.
    ProviderRetryFinished {
        /// Step index, starting at one.
        step: u32,
    },
    /// A plan or usage limit is reached, and the request waits until it resets
    /// before it is sent again.
    LimitWait {
        /// Step index, starting at one.
        step: u32,
        /// When it goes on.
        until: std::time::SystemTime,
    },
    /// That wait is over, because the time came or the turn was stopped.
    LimitWaitEnded {
        /// Step index, starting at one.
        step: u32,
        /// How long it was.
        waited: Duration,
    },
    /// A step's request failed and is being sent again.
    ///
    /// The retry streams its answer from the beginning, so the text and
    /// reasoning already reported for this step belong to the failed attempt
    /// and should be dropped.
    StepRestarted {
        /// Step index, starting at one.
        step: u32,
    },
    /// Assistant text arrived.
    TextDelta {
        /// The appended text.
        delta: String,
    },
    /// Reasoning text arrived.
    ReasoningDelta {
        /// The appended text.
        delta: String,
    },
    /// A tool call sent in a near-miss form was resolved to the call it meant.
    CallRepaired {
        /// Identifier assigned by the model.
        id: String,
        /// The tool name the model sent.
        from: String,
        /// The tool the call runs as.
        to: String,
        /// What was changed in the arguments, as short phrases.
        repairs: Vec<String>,
    },
    /// A pre-tool hook replaced a call's arguments before policy checked it again.
    ToolRewritten {
        /// The call with its new arguments.
        call: PreparedCall,
        /// Name of the hook.
        hook: String,
    },
    /// A tool call is about to run.
    ToolStarted {
        /// The call.
        call: PreparedCall,
        /// What the tool does.
        activity: Activity,
    },
    /// A tool call finished.
    ToolFinished {
        /// The call.
        call: PreparedCall,
        /// What the tool returned, before the turn bounds it for the model.
        output: ToolOutput,
        /// Time the tool spent executing.
        elapsed: Duration,
    },
    /// The live plan changed after an allowed tool call.
    PlanUpdated {
        /// Complete replacement snapshot with its monotonically increasing version.
        update: rune_tools::PlanUpdate,
    },
    /// A tool call was refused by policy, a pre-tool hook, or a turn guard.
    ToolDenied {
        /// The call.
        call: PreparedCall,
        /// The deciding rule, hook, or guard and its explanation.
        reason: String,
    },
    /// Steering was drained at a boundary.
    SteeringApplied {
        /// The boundary.
        boundary: Boundary,
        /// How many messages were applied.
        count: usize,
        /// The user turn they became.
        text: String,
    },
    /// A line for the user about how the run is going, outside the reply.
    Notice {
        /// The text to show.
        text: String,
    },
    /// Old tool results were replaced by receipts before a model request.
    ContextPruned {
        /// Results replaced.
        results: usize,
        /// Estimated request tokens freed.
        tokens_freed: u64,
    },
    /// Earlier context was summarized before a model request.
    ContextCompacted {
        /// Original turns replaced by the summary.
        removed_turns: usize,
        /// Turns remaining, including the summary.
        remaining_turns: usize,
        /// Estimated request tokens before the compaction.
        before_tokens: u64,
        /// Estimated request tokens after it.
        after_tokens: u64,
        /// Whether it ran early, at a settled point, rather than at the ceiling.
        settled: bool,
    },
    /// A turn that changed files without checking them was asked to verify.
    VerificationRequested,
    /// The turn finished.
    Finished {
        /// How it ended.
        reason: StopReason,
        /// Token usage billed across every step of the turn.
        usage: Usage,
        /// Token usage of the turn's last request alone.
        last_request: Usage,
        /// Steps taken.
        steps: u32,
    },
}

/// Largest output ceiling a request asks for when the model's own is known.
///
/// A dialect that requires a ceiling falls back to a small one, which cuts a
/// long file write short. The model's published maximum is often far larger,
/// and the context estimate reserves whatever a request asks for, so the
/// ceiling is capped where it still leaves most of a window for input.
pub const MAX_REQUESTED_OUTPUT_TOKENS: u64 = 32 * 1024;

/// Sent with a prompt while a session is planning.
///
/// Carried in the user turn rather than the instructions, so entering and
/// leaving plan mode never changes the cached prefix of the request. Every
/// front end that offers plan mode sends this text.
pub const PLAN_MODE_NOTE: &str = "<plan_mode>The session is in plan mode: changes and \
commands are refused. Investigate with reads, then record a step-by-step plan with \
update_plan and explain it. The user will leave plan mode to carry it out.</plan_mode>";

/// Everything the loop needs from its host.
///
/// A part without a default is one a host may leave out, but not forget: it
/// writes the part or names it in [`host_without`](crate::host_without).
///
/// The loop owns no product state: sessions, credentials, and presentation all
/// arrive through this trait, which is what lets the same loop serve the command
/// line, an editor, and a test.
pub trait Host {
    /// Returns a provider dialect for the active model.
    fn dialect(&self) -> &dyn Provider;

    /// Returns the endpoint to reach. A host whose credential can be replaced
    /// while it runs returns a copy.
    fn endpoint(&self) -> std::borrow::Cow<'_, Endpoint>;

    /// Returns the model identifier.
    ///
    /// Owned rather than borrowed because the model can be changed while a
    /// session is running, so it lives behind a lock and cannot be handed out
    /// as a reference. It is read once per request attempt, not per token.
    fn model(&self) -> String;

    /// Returns the system instructions.
    fn instructions(&self) -> String;

    /// Returns the tools available for this turn.
    ///
    /// Must return the same list, in the same order and with the same bytes,
    /// for every request of a session.
    fn tools(&self) -> Vec<ToolSpec>;

    /// Returns how many leading bytes of the instructions are the same in
    /// every workspace; zero when the instructions are not split.
    fn stable_instructions_len(&self) -> usize {
        0
    }

    /// Returns the bytes of each instruction section, for a context breakdown;
    /// all zero when the host does not record them.
    fn instruction_sizes(&self) -> crate::tokens::InstructionSizes {
        crate::tokens::InstructionSizes::default()
    }

    /// Returns the registered tool's activity for event presentation.
    ///
    /// Hosts with a registry should return its declared activity. When none
    /// is supplied, built-in names retain their usual labels and other names
    /// are presented as executions.
    fn tool_activity(&self, _name: &str) -> Option<Activity> {
        None
    }

    /// Whether a read-only tool gives the same result again as long as nothing here
    /// changed a file, so that a repeated call need not run.
    ///
    /// So it is with the tools that read the workspace. One of the program around the
    /// host may tell how far a build is, and is asked each time.
    fn reads_only_the_workspace(&self, _name: &str) -> bool {
        true
    }

    /// Returns the permission target declared by the tool that will execute.
    ///
    /// Hosts with a registry should resolve through that registry, including
    /// returning `None` when the registered tool declares no target. Hosts
    /// without a registry retain the built-in target resolution by default.
    fn tool_permission_target(&self, name: &str, arguments: &serde_json::Value) -> Option<String> {
        infer_target(name, arguments)
    }

    /// Offers a thread-safe executor for a registered read-only tool.
    ///
    /// Returning `Some(self)` opts this call into native concurrent execution.
    /// Hosts must check the tool's read-only contract, rather than its name.
    /// Policy and events stay on the turn thread; only execution is delegated.
    /// Hosts without this capability and WebAssembly hosts execute in order.
    #[cfg(not(target_family = "wasm"))]
    fn concurrent_tool_host(&self, _name: &str) -> Option<&(dyn Host + Sync)> {
        None
    }

    /// Returns the reasoning effort to request.
    fn effort(&self) -> Effort;

    /// Returns the largest answer the model is known to produce, if known.
    fn max_output_tokens(&self) -> Option<u64>;

    /// Returns the model's context window in tokens, if known.
    ///
    /// A known window lowers the per-result cap to a share of it, so a model
    /// with a small window is not handed results that crowd out the rest.
    fn context_window(&self) -> Option<u64>;

    /// Returns the model that summarizes a conversation too large for its
    /// own model, when one is configured.
    fn compaction_model(&self) -> Option<String> {
        None
    }

    /// Returns the context window of the compaction model, if known.
    fn compaction_window(&self) -> Option<u64> {
        None
    }

    /// Returns the client this turn sends through.
    ///
    /// A native build defaults to the workspace transport, one per turn, which
    /// is what gives every step of that turn one connection pool.
    #[cfg(not(target_family = "wasm"))]
    fn fetch(&self) -> Box<dyn Fetch> {
        Box::new(transport::UreqFetch::new())
    }

    /// Returns the client this turn sends through.
    ///
    /// A target where the built-in client cannot exist has no default, so a
    /// host there supplies its own rather than the loop inventing one that
    /// cannot open a socket.
    #[cfg(target_family = "wasm")]
    fn fetch(&self) -> Box<dyn Fetch>;

    /// Returns whether fast mode is requested.
    fn fast_mode(&self) -> bool;

    /// Returns the upstream provider preference.
    fn provider_order(&self) -> Vec<String>;

    /// Returns whether requests are restricted to that preference.
    fn provider_strict(&self) -> bool;

    /// Returns how requests for this model are shaped.
    fn compat(&self, model: &str) -> (EndpointCompat, ModelTraits);

    /// Prepares context immediately before sending a model request.
    ///
    /// A host may compact history and update the plan's messages. Context policy
    /// is its decision.
    fn prepare_request(
        &self,
        history: &mut History,
        plan: &mut RequestPlan,
        client: &dyn Fetch,
    ) -> Result<()>;

    /// Observes a completed provider response before recording or executing it.
    /// Hosts may retain finish metadata needed by their output contract.
    fn observe_response(&self, outcome: &StreamOutcome);

    /// Counts a request that failed or was stopped after the provider had
    /// reported what it used, which it charges for as for an answer.
    fn request_cut(&self, usage: &Usage);

    /// Returns the request body `prepare_request` serialized, when it
    /// serialized the plan exactly as it left it, so the loop sends that text
    /// instead of serializing the whole conversation a second time.
    ///
    /// A host that changes the plan after serializing it returns `None`.
    fn take_encoded_request(&self) -> Option<String> {
        None
    }

    /// Compacts now, returning true when the history was shortened.
    ///
    /// The client is the turn's own, so the summary request goes the same way
    /// the rejected one did.
    fn compact_now(
        &self,
        history: &mut History,
        client: &dyn Fetch,
        reason: CompactReason,
    ) -> Result<bool>;

    /// Called when `model` rejected a request of an estimated `tokens` input
    /// tokens as too long, so a host can remember the bound for later runs.
    fn observed_overflow(&self, model: &str, tokens: u64);

    /// Called after a summary is accepted and before it replaces earlier turns.
    fn before_compaction(&self, _history: &History) {}

    /// Called before a summary request is built; `automatic` is false for a
    /// compaction the user asked for.
    fn pre_compact(&self, automatic: bool);

    /// Called when a turn is about to end by itself, with its final text and
    /// how many times it was already continued. A hook name and message ask
    /// the model to go on.
    fn turn_end(&self, text: &str, continues: u32) -> Option<(String, String)>;

    /// Called last when a turn is about to end by itself. A note, with the kind it is
    /// counted under, has the model go on: to write its final text in another form, which
    /// is what [`OUTPUT_SCHEMA`] says, or to see to something it left.
    fn answer_note(&self, text: &str) -> Option<(&'static str, String)>;

    /// Called after earlier turns were replaced, before the request is rebuilt.
    ///
    /// The report carries the summary request's usage, which no other path
    /// records, so a host that counts usage adds it here. `by` is the model that
    /// wrote the summary when the conversation was leaving that one, which
    /// another provider may serve at another price; otherwise the host's own did.
    fn context_replaced(
        &self,
        report: &crate::compaction::CompactionReport,
        by: Option<&crate::earlier::Earlier>,
    );

    /// Called with the usage of summary requests whose compaction failed, which
    /// no report carries, so the host can still count what they cost. `by` is as
    /// in [`Host::context_replaced`].
    fn compaction_abandoned(&self, usage: &Usage, by: Option<&crate::earlier::Earlier>);

    /// Called once for each note the harness adds to a turn, by kind:
    /// `last_step`, `interrupted`, `output_limit`, `continue`, `child_result`,
    /// `question_nudge`, `check_failed`, `verification`, `hook_continue`,
    /// `judge_continue`, `tests_changed`, `stall` or `repeat`. Lets a run
    /// count what it was told.
    fn note_added(&self, _kind: &'static str) {}

    /// Whether a turn that changed lines of existing tests is asked, once,
    /// to put them back unless the task asked for the change. True by default,
    /// so that every host says the same of the same change.
    fn guards_tests(&self) -> bool {
        true
    }

    /// Whether a turn that changed files and checked them is asked, once,
    /// before it finishes, to test what the request and the code's docs state
    /// beyond what the tests it ran cover. False by default.
    fn checks_contract(&self) -> bool {
        false
    }

    /// Whether each step's tool results end with the run's meter line.
    fn meters_steps(&self) -> bool {
        false
    }

    /// The cost in millionths of a dollar of one request that just ended, when
    /// the prices of its model are known. Asked for each response, because a
    /// long prompt has other prices than a short one, and kept on its usage.
    /// `provider` names the one that served it when that is another than the one
    /// in use.
    fn step_cost(&self, provider: Option<&str>, model: &str, usage: &Usage) -> Option<u64>;

    /// Returns what to append to this step's last tool result. Called once per step after
    /// every result is final.
    fn step_appendix(&self, history: &History, results: &[CallResult]) -> Option<Appendix>;

    /// Called as each history change a resume must repeat happens.
    fn journal(&self, entry: &JournalEntry);

    /// Called before a file tool replaces what a file holds and somebody else wrote
    /// during this turn, so that the host can keep it. `raw` is the path as the model
    /// wrote it. `mixed` says that the turn had changed the file before them.
    fn before_replacing(&self, _raw: &str, _path: &Utf8Path, _mixed: bool) {}

    /// Called once per step with that step's results exactly as the history
    /// will hold them, after hooks, the appendix and the meter line, and
    /// before the next request. A host that keeps a session writes them here,
    /// so a run killed later still has every step it completed.
    fn step_results(&self, results: &[CallResult]);

    /// The other providers the user could go on with right now, by name. When a
    /// limit of the one in use lasts longer than a turn waits at once and there
    /// is another, the turn ends and says so instead of waiting it out.
    fn other_providers(&self) -> Vec<String>;

    /// How long this host waits for a limit to reset. A host that can wait for one
    /// is told of a rate limit that lasts, as of one of the plan. None waits for
    /// no such limit.
    fn limit_wait(&self) -> Option<&LimitWait>;

    /// Work that calls leave running after they were answered, for a host whose
    /// tools do so.
    fn late_work(&self) -> Option<&dyn LateWork>;

    /// Asks the user whether a command may reach `host`, a name with its port,
    /// after a call with these arguments was refused it. The command of a subagent
    /// runs apart from its parent's calls and is asked about here.
    fn host_refused(&self, host: &str, arguments: &serde_json::Value) -> HostAnswer;

    /// Records delegated provider usage without adding child conversation events.
    /// `provider` names the one that served it when that is another than the one
    /// in use.
    fn record_child_usage(&self, provider: Option<&str>, model: &str, usage: &Usage);

    /// Refuses more spending once this host's limit is reached. A subagent asks
    /// its parent before each of its own requests; a host checks its own turns
    /// in `prepare_request`.
    fn check_spending(&self) -> Result<()>;

    /// Reports an event.
    fn emit(&self, event: Event);

    /// Credential values to replace in tool output before the model, the
    /// journal or a hook sees it: the active key and the values of the
    /// variables withheld from commands.
    fn secrets(&self) -> Vec<String> {
        rune_net::redact::known_secrets(
            &self.endpoint().credential,
            &self.context().environment.withheld,
        )
    }

    /// Runs the user's hooks after all policy checks, before execution.
    ///
    /// Called once on the turn thread for each eligible call, including concurrent
    /// reads and retained-result reads. A veto or an error prevents execution and
    /// is what the model is told. Hosts must bound external hook execution
    /// themselves.
    fn pre_tool_outcome(&self, call: &PreparedCall) -> Result<PreToolOutcome>;

    /// Runs the user's hooks on each finalized result, once on the turn thread, in
    /// request order, and returns what they change.
    ///
    /// Includes refused calls, concurrent reads, and retained-result reads after
    /// result budgets are applied. Hosts must redact data and bound external
    /// execution.
    fn post_tool_effect(&self, result: &CallResult) -> Option<PostToolEffect>;

    /// Executes a tool call, after policy has allowed it.
    fn execute(&self, name: &str, arguments: &serde_json::Value) -> Result<ToolOutput>;

    /// Resolves policy for a tool call.
    ///
    /// Returns the outcome and, for an explanation, the deciding rule.
    fn decide(&self, name: &str, target: Option<&str>) -> (Outcome, String);

    /// Names the call the next decision is about, for a host that has to show
    /// which call it is asking about.
    fn deciding(&self, _call: &PreparedCall) {}

    /// Resolves policy for a call from the rules and mode alone, without asking a
    /// person or running a review. Used where the loop only needs to know whether
    /// something is already allowed.
    fn decide_quietly(&self, _name: &str, _target: Option<&str>) -> Outcome {
        Outcome::Ask
    }

    /// Resolves a call like [`Host::decide`], with its arguments in view, so
    /// an approval can show what the call would do. The arguments never
    /// change the scope that is approved.
    fn decide_with_arguments(
        &self,
        name: &str,
        target: Option<&str>,
        _arguments: &serde_json::Value,
    ) -> (Outcome, String) {
        self.decide(name, target)
    }

    /// Resolves a separate user decision for private-network access, including
    /// this fetch's redirects. A model review or full-access mode is insufficient.
    /// Hosts without a user approval path refuse it by default.
    fn decide_private_network(&self, _target: Option<&str>) -> (Outcome, String) {
        (
            Outcome::Deny,
            "private-network access requires user authority".to_owned(),
        )
    }

    /// Resolves the user's own decision to run one command outside the sandbox
    /// they chose. As with private-network access, no rule, mode or review
    /// stands in for it, and a host that cannot ask refuses.
    fn decide_outside_sandbox(
        &self,
        _command: Option<&str>,
        _arguments: &serde_json::Value,
    ) -> (Outcome, String) {
        (
            Outcome::Deny,
            "only the user can allow it, and nothing here can ask them".to_owned(),
        )
    }

    /// Executes with the per-call authority resolved by the loop.
    /// Hosts running web or plan tools must pass this context to their implementation.
    fn execute_with_context(
        &self,
        name: &str,
        arguments: &serde_json::Value,
        _context: &ExecutionContext,
    ) -> Result<ToolOutput> {
        self.execute(name, arguments)
    }

    /// Returns the execution context for this turn.
    fn context(&self) -> ExecutionContext;

    /// The directory whose files tell what a command or a tool of the host's
    /// own changed. None when the host does not say where its tools work, so
    /// what they change is unknown.
    fn changes_workspace(&self) -> Option<Utf8PathBuf> {
        Some(self.context().workspace().to_owned())
    }

    /// Returns the limits in force.
    fn limits(&self) -> BudgetSet {
        BudgetSet::new()
    }

    /// Remaining input plus output tokens for an explicitly budgeted objective.
    /// `None` leaves ordinary conversations and unbudgeted objectives unlimited.
    fn objective_tokens_remaining(&self) -> Option<u64> {
        None
    }

    /// Durably charges one provider attempt, including attempts that failed.
    /// Called before another request can start. Persistence failure stops the turn.
    fn account_objective_tokens(&self, _tokens: u64) -> Result<()> {
        Ok(())
    }

    /// Returns the cancellation flag for this turn.
    fn cancellation(&self) -> Cancellation;

    /// Returns the steering queue for this turn.
    fn steering(&self) -> &SteeringQueue;

    /// Returns the retry policy for a step allowed `max_attempts` requests.
    fn retry_policy(&self, max_attempts: usize) -> RetryPolicy;

    /// Returns true when a cancelled turn should end with
    /// [`StopReason::Cancelled`] and the work done so far, rather than with a
    /// `Cancelled` error.
    fn settles_cancellation(&self) -> bool {
        false
    }

    /// Who or what the model is told ended a call that was cancelled. The
    /// user, unless the host knows better.
    fn stopped_by(&self) -> &'static str {
        "the user"
    }

    /// Called when one request attempt has ended, successfully or not, so a
    /// host can release what it tied to that attempt, such as a body reader
    /// still waiting on a connection the loop has stopped reading.
    fn attempt_finished(&self) {}

    /// Returns true when an oversized result is kept whole behind a handle
    /// that `read_tool_result` reads. A host that offers no such tool returns
    /// false, and its results are cut in place.
    fn retains_results(&self) -> bool {
        true
    }

    /// Returns parts recorded right after a call's result, such as images a
    /// host tool produced. Called once per result, in request order.
    fn tool_attachments(&self, result: &CallResult) -> Vec<ContentPart>;

    /// Returns true when the model can see an image a tool attaches to its
    /// result. Otherwise tools describe images instead.
    fn accepts_images(&self) -> bool;

    /// The provider's own time to wait for a reply's first byte, in
    /// milliseconds, over the `provider_head_timeout_ms` limit.
    fn provider_head_timeout_ms(&self) -> Option<u64>;

    /// The cache routing key every request of the session carries. Without one
    /// each request derives it from its own prefix.
    fn cache_key(&self) -> Option<String>;

    /// The name a gateway that routes by conversation sees for this one.
    /// Without one the process stands for it.
    fn conversation(&self) -> Option<String>;

    /// Whether a reply that ends on a question is told once that nobody can
    /// answer, as in a headless run. False by default.
    fn nudges_questions(&self) -> bool {
        false
    }

    /// The sampling temperature the user chose, over the model's default.
    fn temperature(&self) -> Option<f64>;

    /// Steps this run may still take, when its step limit is bounded. None by
    /// default.
    fn remaining_steps(&self) -> Option<u64> {
        None
    }

    /// The objective to check the result against, when a judge is on. None by
    /// default.
    fn goal_judge(&self) -> Option<String> {
        None
    }

    /// The effort a judge request asks for. `Auto` by default.
    fn lowest_effort(&self) -> Effort {
        Effort::Auto
    }

    /// Called with the usage of each judge request, which reaches no other
    /// per-request record. The turn's usage includes it as well.
    fn record_judge_usage(&self, _usage: &Usage) {}

    /// Called when a turn ends because the provider declined on policy grounds,
    /// with the category when it named one.
    fn refused(&self, category: Option<&str>);
}

/// The lowest effort both the model and the dialect accept, or `Auto`.
/// What the meter line reports after a step.
struct Meter {
    /// The step just taken, counting from one.
    step: u32,
    /// Input tokens of the latest request, which is how full the context is.
    context: Option<u64>,
    /// Tokens this turn has used so far.
    usage: Usage,
    /// What those tokens cost, in millionths of a dollar, when it is known.
    cost: Option<u64>,
    /// Time since the turn began.
    elapsed: Duration,
}

/// One line telling the model where the run stands:
/// `[run] step 3 | context 12.3k tokens | in 40.1k (cached 30.0k) out 2.1k | $0.01 | 1.4 min`.
/// A count the provider did not report is left out rather than guessed.
fn meter_line(meter: &Meter) -> String {
    let mut parts = vec![format!("[run] step {}", meter.step)];
    if let Some(context) = meter.context {
        parts.push(format!("context {} tokens", compact_count(context)));
    }
    let mut tokens = Vec::new();
    if let Some(input) = meter.usage.input_tokens {
        let mut text = format!("in {}", compact_count(input));
        if let Some(cached) = meter.usage.cache_read_tokens.filter(|cached| *cached > 0) {
            let _ = write!(text, " (cached {})", compact_count(cached));
        }
        tokens.push(text);
    }
    if let Some(output) = meter.usage.output_tokens {
        tokens.push(format!("out {}", compact_count(output)));
    }
    if !tokens.is_empty() {
        parts.push(tokens.join(" "));
    }
    if let Some(cost) = meter.cost {
        parts.push(rune_net::cost::short_dollars(cost));
    }
    let tenths = meter.elapsed.as_secs() / 6;
    parts.push(format!("{}.{} min", tenths / 10, tenths % 10));
    parts.join(" | ")
}

/// A count with one decimal past a thousand or a million: `950`, `12.3k`,
/// `1.2M`.
fn compact_count(count: u64) -> String {
    match count {
        0..=999 => count.to_string(),
        1_000..=999_999 => format!("{}.{}k", count / 1_000, (count % 1_000) / 100),
        _ => format!("{}.{}M", count / 1_000_000, (count % 1_000_000) / 100_000),
    }
}

pub fn lowest_accepted_effort(host: &dyn Host) -> Effort {
    let (_, traits) = host.compat(&host.model());
    crate::compaction::lowest_effort(traits.efforts, host.dialect())
}

/// Where a harness note entered the conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotePlacement {
    /// Joined before the user turn at `at`: `{text}\n\n{prompt}`.
    PromptPrefix,
    /// Joined after the user turn at `at`: `{prompt}\n\n{text}`.
    PromptSuffix,
    /// Another text part of the user turn at `at`.
    UserPart,
    /// Its own user turn at position `at`.
    UserTurn,
    /// Its own assistant turn at position `at`.
    AssistantTurn,
}

/// A change to the history the host must journal for resume to rebuild it exactly.
///
/// `at` is the number of turns the history held when the change happened; a
/// note joined to a user turn names that turn's position minus one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JournalEntry {
    /// A harness note entered the conversation.
    Note {
        /// Position, as above.
        at: u64,
        /// Where the note went.
        placement: NotePlacement,
        /// The note's text.
        text: String,
    },
    /// A checkpoint replaced the first `through` turns.
    Checkpoint {
        /// Position, as above.
        at: u64,
        /// Turns the checkpoint replaced.
        through: u64,
        /// The checkpoint turn's text.
        message: String,
    },
    /// A tool result's content was replaced in place.
    ResultReplaced {
        /// Position, as above.
        at: u64,
        /// Call whose result was replaced.
        call_id: String,
        /// The result's new content.
        content: String,
    },
    /// A message of the user was cut, because all of it did not fit.
    MessageCut {
        /// Position, as above.
        at: u64,
        /// The turn it stands in, counted from none before it.
        turn: usize,
        /// The part of the turn.
        part: usize,
        /// What the conversation has of it from here on.
        content: String,
    },
    /// The provider no longer took back the reasoning of the answers so far, and it
    /// was dropped.
    ReasoningDropped {
        /// Position, as above.
        at: u64,
    },
    /// A call ran in a repaired form.
    Repaired {
        /// What was changed.
        repair: CallRepair,
        /// The arguments the conversation shows from here on, under the name it ran as.
        /// None when the call stands there as the model sent it.
        arguments: Option<String>,
    },
    /// Requests ask for another effort from here on.
    Effort {
        /// Position, as above.
        at: u64,
        /// The effort noted, or none to take back the one of the last turn.
        effort: Option<Effort>,
    },
}

/// Text a host appends to the last tool result of a step, with keys marking what it
/// delivered so the history can forget the delivery when the turn carrying it is summarised.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Appendix {
    /// The text added after the result, following a blank line.
    pub text: String,
    /// What the text delivered, for `History::is_delivered`.
    pub keys: Vec<String>,
}

/// Renders changes for the model as one `<context-update>` block, one line each.
#[must_use]
pub fn context_update(lines: &[String]) -> String {
    let mut block = String::from("<context-update>\n");
    for line in lines {
        block.push_str(line);
        block.push('\n');
    }
    block.push_str("</context-update>");
    block
}

/// What is left of a person's words in a prompt a hook changed from `before` to
/// `after`, for whoever judges what that person asked for.
///
/// What the hook added is not theirs, and what it took out was not to be passed
/// on: then it is the words up to the change and those after it.
#[must_use]
pub fn words_left(typed: &str, before: &str, after: &str) -> String {
    // A hook is given the prompt masked.
    let (typed, before) = (secrets::mask_typed(typed), secrets::mask_typed(before));
    if !before.contains(&*typed) || after.contains(&*typed) {
        return typed.into_owned();
    }
    let words =
        |text: &str| -> Vec<String> { text.split_whitespace().map(str::to_owned).collect() };
    let (typed, after) = (words(&typed), words(after));
    let same = |(one, other): &(&String, &String)| one == other;
    let head = typed.iter().zip(&after).take_while(same).count();
    let (rest, left) = (&typed[head..], &after[head..]);
    let tail = rest.iter().rev().zip(left.iter().rev());
    let tail = rest.len().saturating_sub(tail.take_while(same).count());
    format!(
        "{} [...] {}",
        typed[..head].join(" "),
        rest[tail..].join(" ")
    )
}

/// One entry of what a turn said and did, in the order it happened.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Narration {
    /// Text the model wrote between tool calls, or as its answer.
    Text(String),
    /// A tool call, by the identifier the model gave it.
    Call(String),
}

/// Outcome of a completed turn.
#[derive(Clone, Debug)]
pub struct TurnOutcome {
    /// How the turn ended.
    pub stop_reason: StopReason,
    /// Assistant text of the last step.
    pub text: String,
    /// The turn's answer: `text`, after the answer the turn had already given
    /// when it was asked to check its work, because what follows such a
    /// question reports the check and not the change.
    pub answer: String,
    /// Text and tool calls across every step, in order.
    pub narration: Vec<Narration>,
    /// Reasoning the model produced, kept apart from its answer.
    ///
    /// Held separately so a reader can tell thinking from the reply, and so the
    /// two are never interleaved in one blob.
    pub reasoning: String,
    /// Usage billed across every step, summed because each step is a request
    /// of its own.
    pub usage: Usage,
    /// Usage of the last request alone.
    ///
    /// Its input is the whole conversation as last sent, which is how full the
    /// context window is. The summed usage counts that conversation once per
    /// step, so it cannot answer that question.
    pub last_request: Usage,
    /// Steps taken.
    pub steps: u32,
    /// Tool calls made, in order. Of a long turn only the last results are whole,
    /// about a megabyte of them; the older keep their beginning. The history has
    /// what the model was given.
    pub calls: Vec<CallResult>,
    /// Calls that ran in a repaired form, in order.
    pub repairs: Vec<CallRepair>,
    /// How many calls were repaired.
    pub repaired_calls: u32,
    /// Whether a check ran after the turn's last change to a file.
    pub verification: Verification,
    /// The turn's changed files and its latest check after the last change.
    pub checks: CheckSummary,
    /// Why the turn stopped early, when it did. Usage, steps and text still
    /// describe everything that completed before the failure.
    pub error: Option<RuneError>,
    /// The goal judge's rounds and last verdict, when a judge ran.
    pub judge: Option<JudgeReport>,
}

/// What a turn that ends now has shown.
fn checks_of(calls: &[CallResult], stall_noted: bool, history: &History) -> CheckSummary {
    CheckSummary {
        changed_after: history.views.changed_after(),
        ..verify::summarize(calls, stall_noted)
    }
}

/// What the goal judge did during a turn.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct JudgeReport {
    /// Judge requests made.
    pub rounds: u32,
    /// The last verdict: `done`, `continue` or `blocked`, or `failed` when
    /// the judge request itself failed or no reply could be read.
    pub last_status: String,
    /// The reason given with the last verdict.
    pub last_reason: String,
    /// Usage of the judge requests, also counted in the turn's usage.
    pub usage: Usage,
}

impl JudgeReport {
    /// Where the goal stood at the last verdict.
    #[must_use]
    pub fn goal(&self) -> GoalState {
        match self.last_status.as_str() {
            "done" => GoalState::Met,
            "continue" => GoalState::NotMet,
            "blocked" => GoalState::Blocked,
            _ => GoalState::Unknown,
        }
    }
}

/// Where the goal of a run stands at its end.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GoalState {
    /// The judge found it met.
    Met,
    /// Something is missing still.
    NotMet,
    /// It cannot be reached without something the run does not have.
    Blocked,
    /// No verdict could be had.
    Unknown,
}

impl GoalState {
    /// The name in results.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Met => "met",
            Self::NotMet => "not_met",
            Self::Blocked => "blocked",
            Self::Unknown => "unknown",
        }
    }
}

/// A call that ran in a repaired form.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CallRepair {
    /// Identifier assigned by the model.
    pub id: String,
    /// The tool name the model sent.
    pub from: String,
    /// The tool the call ran as.
    pub to: String,
    /// What was changed in the arguments, as short phrases.
    pub repairs: Vec<String>,
}

impl CallRepair {
    fn new(id: &str, resolved: &Resolved) -> Self {
        Self {
            id: id.to_owned(),
            from: resolved
                .renamed_from
                .clone()
                .unwrap_or_else(|| resolved.name.clone()),
            to: resolved.name.clone(),
            repairs: resolved.repairs.clone(),
        }
    }
}

impl TurnOutcome {
    /// Returns the error as `Err` for hosts that end the exchange on any failure.
    pub fn into_strict(self) -> Result<Self> {
        match self.error {
            Some(error) => Err(error),
            None => Ok(self),
        }
    }
}

/// The stop reason a turn reports when it ends on `error`.
#[must_use]
pub fn stop_reason_for(error: &RuneError) -> StopReason {
    match (error.code(), error.detail().invariant.as_deref()) {
        (ErrorCode::Cancelled, _) => StopReason::Cancelled,
        (_, Some("objective_token_budget")) => StopReason::ObjectiveBudget,
        (_, Some("max_consecutive_tool_failures")) => StopReason::Stalled,
        (_, Some("session_spend_cents")) => StopReason::SpendLimit,
        (_, Some("run_timeout")) => StopReason::TimeLimit,
        _ => StopReason::ProviderFailure,
    }
}

/// Returns the command of a shell `run` call.
pub(crate) fn shell_run_command(arguments: &str) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(arguments).ok()?;
    if value.get("action").and_then(serde_json::Value::as_str) != Some("run") {
        return None;
    }
    value
        .get("command")
        .and_then(serde_json::Value::as_str)
        .map(|command| command.trim().to_owned())
}

/// The kind of a note that asks for the whole answer again in the form a schema has.
pub const OUTPUT_SCHEMA: &str = "output_schema";

/// Ends a note that follows an answer. Without it a model thanks the user for a
/// note they never wrote, or gives the whole answer again.
#[macro_export]
macro_rules! after_an_answer {
    () => {
        " This check is automatic. The user did not write it and has your answer above, so \
         reply only with what is new.</harness_check>"
    };
}

/// Asks the model to check a change before the turn ends.
///
/// Sent as a turn from the harness, and only once per configured reminder,
/// so a model that has a reason not to run anything can say so and finish.
const VERIFICATION_REMINDER: &str = concat!(
    "<harness_check>Files were changed and nothing has run since the last change to check it. \
     Run the focused test, build, or command that exercises the change and report what it \
     shows, or say why it cannot be run.",
    after_an_answer!()
);

/// Asked once before a checked turn finishes, when the host checks the contract.
const CONTRACT_NOTE: &str = "<harness_check>Passing tests show only what they cover. Before \
you finish, read the request again and the comments and docs of the code you changed, list \
each behaviour they state (error cases, boundaries, signs, empty and absent values), and \
check every one that no test you ran covers, for example with a one-line command. Fix what \
does not hold, then give your final answer.</harness_check>";

/// Began the note earlier versions sent about a check of a part of the suite. A
/// session they saved still holds it.
const PARTIAL_CHECK: &str = "<harness_check>The last check after your change, ";

/// Times turn-end hooks may continue a turn before it ends regardless.
const MAX_HOOK_CONTINUES: u32 = 3;

/// Tells the model a turn-end hook asked for more.
fn hook_continue_note(name: &str, message: &str) -> String {
    format!("<harness_check>Hook `{name}` asks you to continue: {message}</harness_check>")
}

/// Tells the model its last check after a change failed, once per turn.
const CHECK_FAILED_NOTE: &str = "<harness_check>The last check after your changes failed: \
`{command}` ({detail}). Fix it, or say why it cannot pass, before finishing.{end}";

/// Asks for competing explanations when the work has stopped making progress.
const STALL_NOTE: &str = "<harness_check>The same check is still failing after {n} {changes}. \
Before changing more code: state two different explanations for the failure, then run one \
command that tells them apart.</harness_check>";

/// Fills the stall note for a number of changes.
fn stall_note(changes: usize) -> String {
    let noun = if changes == 1 { "change" } else { "changes" };
    STALL_NOTE
        .replace("{n}", &changes.to_string())
        .replace("{changes}", noun)
}

/// Appends the stall note to the first result of the batch that completes a
/// stall. Returns the bytes appended, or `None` when no result does.
fn note_stall(calls: &mut Vec<CallResult>, results: &mut Vec<CallResult>) -> Option<usize> {
    let base = calls.len();
    calls.append(results);
    let found = (base..calls.len())
        .find_map(|index| verify::stall_at(calls, index).map(|stall| (index, stall)));
    let appended = found.and_then(|(index, stall)| {
        let changes = match stall {
            verify::Stall::SameFailure { changes } | verify::Stall::SameFile { changes, .. } => {
                changes
            }
        };
        let note = format!("\n\n{}", stall_note(changes));
        let result = calls.get_mut(index)?;
        result.output.text.push_str(&note);
        Some(note.len())
    });
    *results = calls.split_off(base);
    appended
}

/// Longest command, in bytes, the failed-check note repeats.
const NOTE_COMMAND_BYTES: usize = 200;

/// Most failing test names the failed-check note lists.
const NOTE_FAILING_NAMES: usize = 5;

/// Most test files the changed-tests note names.
const NOTE_TEST_FILES: usize = 5;

/// The note for a turn that changed lines of existing tests.
fn tests_changed_note(paths: &[String]) -> String {
    let mut named: Vec<String> = paths
        .iter()
        .take(NOTE_TEST_FILES)
        .map(|path| format!("`{path}`"))
        .collect();
    if paths.len() > NOTE_TEST_FILES {
        named.push(format!(
            "{} more",
            paths.len().saturating_sub(NOTE_TEST_FILES)
        ));
    }
    format!(
        "<harness_check>You changed lines of existing tests: {}. Unless the task asked you to \
         change them, put those lines back as they were, keep any tests you added, and change \
         the code so the tests pass as written. If it did ask, or they are as they were, say so \
         in one sentence.{}",
        named.join(", "),
        after_an_answer!()
    )
}

/// Whether an answer says itself that a check failed. A project can have tests that fail on
/// this machine whatever anybody does, and the note would ask for what was just said.
fn owns_up(answer: &str, record: &verify::CheckRecord) -> bool {
    let answer = answer.to_lowercase();
    let names = |failing: &String| {
        let name = failing
            .rsplit(['/', ':', '.', ' '])
            .next()
            .unwrap_or(failing);
        name.len() > 3 && answer.contains(&name.to_lowercase())
    };
    record.failing.iter().any(names)
        || ["fails", "failed", "failing", "failure"]
            .iter()
            .any(|word| admits(&answer, word))
}

/// Whether a word stands in a text without a "no", a "none" or a zero before it.
fn admits(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(at, _)| {
        let before = text.get(..at).unwrap_or_default();
        let last = before.split_whitespace().next_back().unwrap_or_default();
        !matches!(
            last.trim_matches(|letter: char| !letter.is_alphanumeric()),
            "0" | "never" | "no" | "none" | "nothing" | "without" | "zero"
        )
    })
}

/// Fills the failed-check note for one check.
fn check_failed_note(record: &verify::CheckRecord) -> String {
    let mut command =
        rune_tools::workspace::truncate_to_bytes(&record.command, NOTE_COMMAND_BYTES).to_owned();
    if command.len() < record.command.len() {
        command.push_str("...");
    }
    let detail = if record.command.starts_with("syntax_diagnostics ") && record.exit_code.is_none()
    {
        "diagnostics reported".to_owned()
    } else {
        let mut detail = match record.exit_code {
            Some(code) => format!("exit {code}"),
            None => "no exit status".to_owned(),
        };
        if !record.failing.is_empty() {
            let names: Vec<&str> = record
                .failing
                .iter()
                .take(NOTE_FAILING_NAMES)
                .map(String::as_str)
                .collect();
            let _ = write!(detail, ", failing: {}", names.join(", "));
        }
        detail
    };
    CHECK_FAILED_NOTE
        .replace("{end}", after_an_answer!())
        .replace("{command}", &command)
        .replace("{detail}", &detail)
}

/// Whether a message is one of the loop's own notes to the model, and not
/// something its user wrote.
#[must_use]
pub fn is_harness_note(text: &str) -> bool {
    text.starts_with("<harness_check>") && text.ends_with("</harness_check>")
}

/// Said when a turn goes on because nothing checked its change.
pub const CHECK_ASKED: &str = "not tested yet; Rune asked for a test run";

/// What a person was shown when the loop sent this note, for a session that is
/// drawn again. `None` for a note that was sent without a word.
#[must_use]
pub fn note_shown(text: &str) -> Option<&'static str> {
    let begins = |note: &str| {
        // The words up to what is filled in.
        let fixed = note.split(['`', '{']).next().unwrap_or(note);
        text.starts_with(fixed)
    };
    if text == INTERRUPTED_CONTINUE {
        Some(CUT_NOTICE)
    } else if text == VERIFICATION_REMINDER
        || text == CONTRACT_NOTE
        || begins(CHECK_FAILED_NOTE)
        || begins(PARTIAL_CHECK)
    {
        Some(CHECK_ASKED)
    } else {
        None
    }
}

/// Why a host is asked to compact outside its own trigger.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CompactReason {
    /// The provider rejected the request as longer than the context window.
    Overflow {
        /// Estimated input tokens of the rejected request.
        rejected_tokens: u64,
        /// Estimated input tokens the next request should stay under.
        target_tokens: u64,
    },
}

/// Share of the rejected request, in percent, that each successive overflow
/// compaction aims for.
const OVERFLOW_TARGETS: [u64; 4] = [85, 70, 50, 35];

/// Hint for a request refused with an empty body that was too small to be
/// an overflow.
pub const EMPTY_REFUSAL_HINT: &str = "the endpoint refused the request without saying why; it is well under the model's context window, so check the model id and the provider's status";

/// Hint for a request the provider rejected as too long, once compacting
/// cannot or did not help.
pub const OVERFLOW_HINT: &str = "the conversation no longer fits the model's context window; start a new session or lower the size of tool results";

/// Tells the model the request it is answering is the last one the run allows.
pub const LAST_STEP_NOTE: &str = "<harness_check>This is the last step allowed in this run. \
Do not call tools. Say what is done, what was checked and how, and what remains.</harness_check>";

/// Answer recorded for a call the model made on the last allowed step.
const LAST_STEP_REFUSAL: &str = "not run: the step limit was reached";

/// Asks again after a reply the output limit cut off before it said anything.
const OUTPUT_LIMIT_RETRY: &str = "<harness_check>Your last reply reached the output \
token limit before giving any answer. Answer again more briefly: think less, and split \
large writes into smaller steps.</harness_check>";

/// Asks for the rest of a reply whose stream was cut before it ended.
const INTERRUPTED_CONTINUE: &str = "<harness_check>The previous response was interrupted. \
Continue from where it stopped without repeating what is already there.</harness_check>";

/// Asks about a call that was written as text and may only have been shown.
const TEXT_CALL_NOTE: &str = "<harness_check>Your reply ends with a tool call written as text, \
and it was not run. If you meant to make that call, reply with the call alone. If you only \
showed it, say so in one sentence.</harness_check>";

/// Cut streams continued in a row before the next cut is retried in full.
const MAX_CUT_CONTINUATIONS: u8 = 2;

/// Shown when a cut stream is kept and continued rather than sent again.
pub const CUT_NOTICE: &str = "connection lost, going on";

/// Asks for the rest of a reply the output limit cut off.
const CONTINUE_NOTE: &str = "<harness_check>Your reply was cut at the output limit. Continue \
exactly where it stopped. Do not repeat or apologise. Write large files in smaller pieces.</harness_check>";

/// Answers a tool call whose arguments the output limit cut off.
const CUT_CALL_NOTE: &str = "<harness_check>Your tool call was cut at the output limit before \
its arguments were complete. Send a smaller call: split a large write into several edits.</harness_check>";

/// Consecutive continuations allowed before the turn stops at the output limit.
const MAX_CONTINUATIONS: u32 = 2;

/// Asks for a verdict on the objective from the evidence in the conversation.
const JUDGE_PROMPT: &str = "<goal_judge>\nObjective: {objective}\nHarness record: verification {verdict}{last_check}.\n\
Decide whether the objective is met. Only tool results in this conversation count as evidence; \
the assistant saying the work is done is not evidence. Reply with one JSON object and nothing else:\n\
{\"status\": \"done\" | \"continue\" | \"blocked\", \"reason\": \"one sentence\", \"next\": \"the next concrete step when status is continue\"}\n</goal_judge>";

/// Resumes the turn with the judge's next step.
const JUDGE_CONTINUE: &str =
    "<harness_check>The objective is not met yet: {reason} Next: {next}</harness_check>";

/// Judge requests allowed in one turn.
const JUDGE_MAX_ROUNDS: u32 = 20;

/// Identical reasons in a row after which the judge is no longer followed.
const JUDGE_SAME_REASON: u32 = 3;

/// Longest judge reason or next step carried into the conversation, in bytes.
const JUDGE_TEXT_BYTES: usize = 500;

/// Next step used when the judge asks to continue and names none.
const JUDGE_DEFAULT_NEXT: &str = "decide the next step from the evidence above.";

/// Reason recorded when no judge reply decodes.
const JUDGE_UNREADABLE: &str = "the judge reply could not be read";

/// Follows the question when the first reply to it did not decode.
const JUDGE_AGAIN: &str =
    "\nYour last reply to this could not be read. Begin the reply with { and end it with }.";

/// Runs one turn to completion.
///
/// Returns the outcome; a failure to reach a terminal state is an error, not a
/// partial success.
pub fn run_turn(history: &mut History, host: &dyn Host) -> Result<TurnOutcome> {
    let asked = history.last().filter(|turn| turn.is_message()).cloned();
    run_steps(history, host).map_err(|err| match asked {
        // The limit of something else, such as a response, names its field.
        Some(asked) if err.code() == ErrorCode::TooLarge && err.field().is_none() => {
            leave_out(history, &asked, err)
        }
        _ => err,
    })
}

/// What does not hold when a message was left out of the conversation.
const PROMPT_FITS: &str = "prompt_fits";

/// Takes a message that no request could carry out of the conversation. It would be
/// part of every later request, and none of them could be sent either. A log says the
/// same by a turn that failed with this code before anything was answered.
fn leave_out(history: &mut History, asked: &Turn, err: RuneError) -> RuneError {
    // Notes may have joined it, and corrections of the user may follow.
    let turns = history.turns();
    let whole = |turn: &Turn| turn.is_message() && turn.parts.starts_with(&asked.parts);
    // It may have been cut before it was refused. Then it is the first that nobody has
    // answered, after a summary where there is one.
    let cut = || {
        let answered = turns
            .iter()
            .rposition(|turn| turn.role == rune_net::message::Role::Assistant);
        let first = answered.map_or(0, |at| at.saturating_add(1));
        let summary = |turn: &Turn| crate::compaction::is_checkpoint(&turn.text());
        let mut open = turns.iter().enumerate().skip(first);
        open.find(|(_, turn)| turn.is_message() && !summary(turn))
            .map(|(at, _)| at)
    };
    let Some(at) = turns.iter().rposition(whole).or_else(cut) else {
        return err;
    };
    history.truncate_to(at);
    let mut said = if err == crate::compaction::cannot_fit_error() {
        RuneError::new(
            ErrorCode::TooLarge,
            "this message is too long for the model's context window, together with the \
             conversation it belongs to; it was left out, and the conversation goes on without it",
        )
        .with_hint(
            "send a shorter one, or save the text to a file and name the file; when a short one \
             does not fit either, start a new session",
        )
    } else {
        let mut said = RuneError::new(
            ErrorCode::TooLarge,
            format!(
                "{}; the message was left out, and the conversation goes on without it",
                err.message().trim_end_matches('.')
            ),
        );
        if let Some(hint) = err.hint() {
            said = said.with_hint(hint);
        }
        said
    };
    if let Some(code) = &err.detail().provider_code {
        said = said.with_provider_code(code.clone());
    }
    said.with_invariant(PROMPT_FITS)
}

/// Whether a turn failed because its message fits no request, so that the message is
/// no part of the conversation.
#[must_use]
pub fn was_left_out(err: &RuneError) -> bool {
    err.detail().invariant.as_deref() == Some(PROMPT_FITS)
}

/// Runs the steps of [`run_turn`].
fn run_steps(history: &mut History, host: &dyn Host) -> Result<TurnOutcome> {
    let limits = host.limits();
    let cancellation = host.cancellation();
    let steering = host.steering();
    let step_limit = limits.get(LimitName::MaxAgentSteps).value().unwrap_or(0);
    // One retry for a reply the output limit cut off before it said anything.
    let mut limit_retry = true;
    // Cut replies continued in a row, and the cut text the next step continues.
    let mut continuations: u32 = 0;
    let mut carried = String::new();
    // Cut streams kept and continued in a row.
    let mut cut_continuations: u8 = 0;
    // Answers with nothing in them, in a row.
    let mut empty_answers = 0_u32;
    let mut reminders = limits
        .get(LimitName::VerificationReminders)
        .value()
        .unwrap_or(0);
    // A failing last check is pointed out once; the harness does not insist.
    let mut failure_noted = false;
    // Changed existing tests are pointed out once per turn.
    let mut tests_noted = false;
    // The contract beyond the tests is asked about once per turn.
    let mut contract_noted = false;
    // A stall is pointed out once per turn.
    let mut stall_noted = false;
    // A headless question is answered with the nudge once per turn.
    let mut question_nudged = false;
    // Times a turn-end hook continued the turn since the last tool call.
    let mut hook_continues: u32 = 0;
    let max_attempts = limits.get_usize(LimitName::ProviderMaxAttempts).max(1);
    let timeouts =
        transport::RequestTimeouts::from_settings(&limits, host.provider_head_timeout_ms());

    secrets::remember_credentials(&host.secrets());
    secrets::learn_project(host.context().workspace());
    let instructions = host.instructions();
    history.set_instructions(instructions);
    crate::prune::unload_skills(history, host);
    history.validate()?;

    let client = host.fetch();
    let started = Instant::now();
    let mut usage = Usage::default();
    let mut last_request = Usage::default();
    let mut calls = Vec::new();
    let mut held = HeldResults::default();
    let mut repairs: Vec<CallRepair> = Vec::new();
    // Reasoning accumulated across steps, so a multi-step turn keeps all of it.
    let mut reasoning = String::new();
    let mut steps: u32 = 0;
    // Requests that returned a response, which is what a failed turn reports
    // as its steps: a step that failed is not counted.
    let mut completed: u32 = 0;
    // Tool-result bytes this turn has retained, shared across its steps. It is
    // lowered before each batch to what the history still holds, so results a
    // compaction or prune removed give their share of the budget back.
    let mut result_bytes: usize = 0;
    // The latest step's answer, kept so a turn stopped at the step limit still
    // returns what the model said in its last step.
    let mut text = String::new();
    // The answer given before a note asked about finished work.
    let mut explained = String::new();
    // An answer with a call in it that may be an example, while that is asked.
    let mut showed: Option<String> = None;
    let mut narration: Vec<Narration> = Vec::new();
    let mut judge: Option<JudgeReport> = None;
    // The judge's last reason, normalized, and how many times in a row it came.
    let mut judge_reason = String::new();
    let mut judge_same: u32 = 0;
    history.views.begin_turn();
    // What commands change, compared beside the requests that follow them.
    let mut watcher = Watcher::new(host.changes_workspace().as_deref(), verify::is_test_path);

    // Ends the turn with what it has so far. The two-argument form ends it on
    // a failure, counting only the requests that completed.
    macro_rules! settle {
        ($reason:expr) => {{
            settle!(@end $reason, steps, None)
        }};
        ($reason:expr, $error:expr) => {{
            settle!(@end $reason, completed, Some($error))
        }};
        (@end $reason:expr, $steps:expr, $error:expr) => {{
            record_changes(&mut watcher, &mut calls, history);
            let stop_reason = $reason;
            let steps = $steps;
            host.emit(Event::Finished {
                reason: stop_reason,
                usage,
                last_request,
                steps,
            });
            return Ok(TurnOutcome {
                stop_reason,
                answer: with_check(&explained, &text),
                text,
                narration,
                reasoning,
                usage,
                last_request,
                steps,
                verification: Verification::of(&calls),
                checks: checks_of(&calls, stall_noted, history),
                calls,
                repaired_calls: u32::try_from(repairs.len()).unwrap_or(u32::MAX),
                repairs,
                error: $error,
                judge,
            });
        }};
    }
    // A failure before any request completed is still an error; after one,
    // the turn keeps what it has.
    macro_rules! fail {
        ($error:expr) => {{
            let error = $error;
            if completed == 0 {
                return Err(error);
            }
            settle!(stop_reason_for(&error), error)
        }};
    }

    loop {
        if host.settles_cancellation() && cancellation.is_cancelled() {
            settle!(StopReason::Cancelled);
        }
        if let Err(err) = cancellation.check() {
            fail!(err);
        }

        // A step limit of zero means unlimited, which is the documented default.
        let stop_reason = if host.objective_tokens_remaining() == Some(0) {
            Some(StopReason::ObjectiveBudget)
        } else if step_limit > 0 && u64::from(steps) >= step_limit {
            Some(StopReason::StepLimit)
        } else {
            None
        };
        if let Some(stop_reason) = stop_reason {
            record_changes(&mut watcher, &mut calls, history);
            let outcome = TurnOutcome {
                stop_reason,
                answer: with_check(&explained, &text),
                text,
                narration,
                reasoning,
                usage,
                last_request,
                steps,
                verification: Verification::of(&calls),
                checks: checks_of(&calls, stall_noted, history),
                calls,
                repaired_calls: u32::try_from(repairs.len()).unwrap_or(u32::MAX),
                repairs,
                error: None,
                judge,
            };
            host.emit(Event::Finished {
                reason: stop_reason,
                usage,
                last_request,
                steps,
            });
            return Ok(outcome);
        }

        // Drain steering before building the request, so the model sees the
        // latest guidance in the same turn rather than the next one. What it
        // asks for replaces the answer given so far.
        if apply_steering(history, steering, Boundary::Model, host) {
            explained.clear();
        }
        // The same way, so what earlier messages said is never written again.
        if let Some(late) = host.late_work().filter(|late| late.ready()) {
            take_arrivals(late, history, host, &mut calls, &mut watcher);
            explained.clear();
        }

        let last_step = step_limit > 0
            && u64::from(steps).saturating_add(1) == step_limit
            && !host.tools().is_empty();
        if last_step {
            push_note(history, host, "last_step", LAST_STEP_NOTE);
        }

        steps = steps.saturating_add(1);
        host.emit(Event::TurnStarted { step: steps });

        let (mut outcome, steering_arrived, measure) = match stream_with_retry(
            client.as_ref(),
            host,
            history,
            steps,
            last_step,
            timeouts,
            max_attempts,
            &cancellation,
            &mut cut_continuations,
            None,
            None,
            false,
        ) {
            Ok(streamed) => {
                completed = completed.saturating_add(1);
                streamed
            }
            // Once the turn is cancelled, whatever the stream failed with is
            // the cancellation's doing.
            Err(err)
                if host.settles_cancellation()
                    && (err.code() == ErrorCode::Cancelled || cancellation.is_cancelled()) =>
            {
                // The step cut off by the cancellation is not counted, as a
                // failed step is not: steps are requests that completed.
                settle!(@end StopReason::Cancelled, completed, None)
            }
            Err(err) => fail!(err),
        };

        // Everything below judges the calls so far by the files they changed.
        record_changes(&mut watcher, &mut calls, history);

        let unclear = take_text_calls(&mut outcome, host, history, showed.is_some());
        if let Some(showed) = showed.take()
            && outcome.tool_calls().is_empty()
        {
            explained = with_check(&explained, &showed);
        }
        host.observe_response(&outcome);
        usage = usage.merge_sum(outcome.usage);
        last_request = outcome.usage;
        if let Some(input_tokens) = outcome.usage.input_tokens
            && input_tokens > 0
        {
            history.set_anchor(crate::tokens::Anchor {
                dialect: host.dialect().name().to_owned(),
                model: host.model(),
                input_tokens,
                measure,
                rewritten: false,
            });
        }

        text = outcome.text();
        if !carried.is_empty() {
            text.insert_str(0, &carried);
            carried.clear();
        }
        // Reasoning is accumulated across steps, so a turn that used several
        // ends up with all of its thinking rather than only the last step's.
        let step_reasoning = outcome.reasoning();
        if !step_reasoning.trim().is_empty() {
            if !reasoning.is_empty() {
                reasoning.push('\n');
            }
            reasoning.push_str(&step_reasoning);
        }
        let finish = outcome.finish.unwrap_or(FinishReason::Stop);
        if finish != FinishReason::MaxTokens {
            continuations = 0;
        }
        if !text.trim().is_empty() {
            empty_answers = 0;
        }
        if !outcome.interrupted {
            cut_continuations = 0;
        }

        // Text from a new step starts a new entry, even with no call between.
        let mut new_step = true;
        for event in &outcome.events {
            match event {
                // The host already received this delta as it arrived; here it is
                // only assembled into the turn's narration.
                rune_net::stream::ProviderEvent::TextDelta { delta } => {
                    match narration.last_mut() {
                        Some(Narration::Text(said)) if !new_step => said.push_str(delta),
                        _ => narration.push(Narration::Text(delta.clone())),
                    }
                    new_step = false;
                }
                rune_net::stream::ProviderEvent::ToolCallEnd { id, .. } => {
                    narration.push(Narration::Call(id.to_string()));
                }
                _ => {}
            }
        }

        // Record the assistant turn, including any replay state the provider
        // requires on the next request.
        let (answer, pending_calls) = answer_turn(&outcome);
        // Reasoning alone, without a word or a call, is no answer either.
        let nothing = finish == FinishReason::Stop
            && text.trim().is_empty()
            && pending_calls.is_empty()
            && !outcome.interrupted;
        let asks_again = nothing && calls.is_empty() && !last_step;
        let recorded = !answer.parts.is_empty() || !pending_calls.is_empty();
        if recorded && !asks_again {
            // The replay value travels with the turn that produced it, because
            // a later request must send it back unchanged and must not inherit
            // it from an earlier turn.
            history.push_assistant_with_replay(answer.parts, answer.replay, answer.origin);
        }

        if pending_calls.is_empty() {
            // A reply whose stream was cut is kept and continued, and the next
            // step's text is joined to it.
            if outcome.interrupted && !last_step && host.objective_tokens_remaining() != Some(0) {
                carried = text.clone();
                push_user_note(history, host, "interrupted", INTERRUPTED_CONTINUE);
                continue;
            }
            // Steering that arrived while the last request was streaming gets a
            // response in this turn rather than the next one. Ending here would
            // drop it: the loop returns without reaching another drain, and a
            // correction typed against the answer being written would never be
            // seen. Continuing is what makes the correction feel delivered.
            //
            // It is drained here rather than left for the next model boundary,
            // so it is recorded and reported once, at the boundary it actually
            // arrived at.
            if !last_step && !steering.is_empty() && host.objective_tokens_remaining() != Some(0) {
                apply_steering(history, steering, Boundary::Finalizing, host);
                explained.clear();
                continue;
            }
            // A turn does not end over work it left running: the next step
            // begins with the result, or with what the user said meanwhile.
            if !last_step
                && host.objective_tokens_remaining() != Some(0)
                && host.late_work().is_some_and(LateWork::wait)
            {
                continue;
            }
            // Nothing at all came. A provider that broke off says it so too, and before
            // any work the same request sent again is an answer more often than not.
            if asks_again {
                empty_answers = empty_answers.saturating_add(1);
                if empty_answers <= MAX_EMPTY_ANSWERS {
                    continue;
                }
                fail!(
                    RuneError::new(ErrorCode::RequestRejected, "the model answered nothing")
                        .with_hint("send the message again, or choose another model")
                );
            }
            if unclear && !last_step && host.objective_tokens_remaining() != Some(0) {
                showed = Some(text.clone());
                push_user_note(history, host, "text_call", TEXT_CALL_NOTE);
                continue;
            }
            // A reply cut off before any answer is asked for once more, shorter.
            // An assistant turn is recorded first, so the roles still alternate.
            if !last_step
                && finish == FinishReason::MaxTokens
                && limit_retry
                && text.trim().is_empty()
                && host.objective_tokens_remaining() != Some(0)
            {
                limit_retry = false;
                if !recorded {
                    host.journal(&JournalEntry::Note {
                        at: position(history.len()),
                        placement: NotePlacement::AssistantTurn,
                        text: NO_REPLY.to_owned(),
                    });
                    history.push_assistant(vec![ContentPart::Text {
                        text: NO_REPLY.to_owned(),
                    }]);
                }
                push_user_note(history, host, "output_limit", OUTPUT_LIMIT_RETRY);
                continue;
            }
            // A reply cut off after it said something is continued where it
            // stopped, and the next step's text is joined to it.
            if !last_step
                && finish == FinishReason::MaxTokens
                && continuations < MAX_CONTINUATIONS
                && !text.trim().is_empty()
                && host.objective_tokens_remaining() != Some(0)
            {
                continuations = continuations.saturating_add(1);
                carried = text.clone();
                push_note(history, host, "continue", CONTINUE_NOTE);
                continue;
            }
            // A turn that changed files and stopped of its own accord is told
            // once when its last check failed, and asked once to check work
            // nothing checked. No extra request is spent on a turn that
            // checked, changed nothing, or ended for another reason.
            // A headless reply that ends on a question is told once that
            // nobody will answer, before the other finish notes.
            if !last_step
                && finish == FinishReason::Stop
                && !question_nudged
                && host.nudges_questions()
                && text.trim_end().ends_with('?')
                && host.objective_tokens_remaining() != Some(0)
            {
                question_nudged = true;
                push_note(history, host, "question_nudge", QUESTION_NUDGE);
                continue;
            }
            if !last_step
                && finish == FinishReason::Stop
                && host.objective_tokens_remaining() != Some(0)
            {
                if !tests_noted && host.guards_tests() {
                    let mut rewritten = verify::rewritten_tests(&calls);
                    rewritten.retain(|path| watcher.still_lacks_lines(path));
                    if !rewritten.is_empty() {
                        tests_noted = true;
                        explained = with_check(&explained, &text);
                        push_note(
                            history,
                            host,
                            "tests_changed",
                            &tests_changed_note(&rewritten),
                        );
                        continue;
                    }
                }
                let verdict = Verification::of(&calls);
                if verdict == Verification::Failed
                    && !failure_noted
                    && let Some(record) = verify::summarize(&calls, stall_noted).last_check
                    && !owns_up(&text, &record)
                {
                    failure_noted = true;
                    explained = with_check(&explained, &text);
                    push_note(history, host, "check_failed", &check_failed_note(&record));
                    host.emit(Event::VerificationRequested);
                    continue;
                }
                if verdict == Verification::Unverified && reminders > 0 {
                    reminders = reminders.saturating_sub(1);
                    explained = with_check(&explained, &text);
                    push_user_note(history, host, "verification", VERIFICATION_REMINDER);
                    host.emit(Event::VerificationRequested);
                    continue;
                }
                if !contract_noted
                    && host.checks_contract()
                    && matches!(
                        verdict,
                        Verification::Verified | Verification::Partial | Verification::Checked
                    )
                {
                    contract_noted = true;
                    explained = with_check(&explained, &text);
                    push_user_note(history, host, "contract", CONTRACT_NOTE);
                    host.emit(Event::VerificationRequested);
                    continue;
                }
                if hook_continues < MAX_HOOK_CONTINUES
                    && let Some((name, message)) = host.turn_end(&text, hook_continues)
                {
                    hook_continues = hook_continues.saturating_add(1);
                    push_user_note(
                        history,
                        host,
                        "hook_continue",
                        &hook_continue_note(&name, &message),
                    );
                    continue;
                }
                if let Some((kind, note)) = host.answer_note(&text) {
                    if kind != OUTPUT_SCHEMA {
                        explained = with_check(&explained, &text);
                    }
                    push_user_note(history, host, kind, &note);
                    continue;
                }
            }
            let reason = if host.objective_tokens_remaining() == Some(0) {
                StopReason::ObjectiveBudget
            } else {
                match finish {
                    FinishReason::Stop | FinishReason::ToolCalls if last_step => {
                        StopReason::StepLimit
                    }
                    FinishReason::Stop => StopReason::Completed,
                    FinishReason::MaxTokens => StopReason::OutputLimit,
                    FinishReason::Refused => StopReason::Refused,
                    FinishReason::ContentFilter => StopReason::ContentFilter,
                    FinishReason::Cancelled => StopReason::Cancelled,
                    FinishReason::ToolCalls => StopReason::Completed,
                    FinishReason::MaxModelTurns => StopReason::StepLimit,
                    FinishReason::ProviderError => StopReason::ProviderFailure,
                }
            };
            if matches!(reason, StopReason::Refused | StopReason::ContentFilter) {
                host.refused(outcome.refusal.as_deref());
            }
            // The judge sees a turn that is about to end by itself. It never
            // runs on the last step the run allows.
            if reason == StopReason::Completed
                && (step_limit == 0 || u64::from(steps) < step_limit)
                && let Some(objective) = host.goal_judge()
            {
                let prompt = judge_prompt(&objective, &calls, stall_noted);
                let (verdict, spent, asked) = match ask_judge(
                    client.as_ref(),
                    host,
                    history,
                    &prompt,
                    steps,
                    timeouts,
                    max_attempts,
                    &cancellation,
                ) {
                    Ok(judged) => judged,
                    Err(err)
                        if err.code() == ErrorCode::Cancelled || cancellation.is_cancelled() =>
                    {
                        if host.settles_cancellation() {
                            settle!(@end StopReason::Cancelled, completed, None)
                        }
                        fail!(err)
                    }
                    Err(err) => (
                        JudgeVerdict {
                            status: "failed".to_owned(),
                            reason: format!("the judge request failed: {}", err.message()),
                            next: String::new(),
                        },
                        Usage::default(),
                        1,
                    ),
                };
                usage = usage.merge_sum(spent);
                host.record_judge_usage(&spent);
                let key = verdict.reason.trim().to_lowercase();
                judge_same = if key == judge_reason {
                    judge_same.saturating_add(1)
                } else {
                    1
                };
                judge_reason = key;
                let report = judge.get_or_insert_with(JudgeReport::default);
                report.rounds = report.rounds.saturating_add(asked);
                report.usage = report.usage.merge_sum(spent);
                report.last_status.clone_from(&verdict.status);
                report.last_reason.clone_from(&verdict.reason);
                if verdict.status == "continue"
                    && report.rounds < JUDGE_MAX_ROUNDS
                    && judge_same < JUDGE_SAME_REASON
                {
                    push_note(
                        history,
                        host,
                        "judge_continue",
                        &judge_continue_note(&verdict.reason, &verdict.next),
                    );
                    continue;
                }
                // Steering that arrived during the judge request would
                // otherwise be dropped with the turn.
                if !steering.is_empty() && host.objective_tokens_remaining() != Some(0) {
                    apply_steering(history, steering, Boundary::Finalizing, host);
                    explained.clear();
                    continue;
                }
            }
            host.emit(Event::Finished {
                reason,
                usage,
                last_request,
                steps,
            });
            return Ok(TurnOutcome {
                stop_reason: reason,
                answer: with_check(&explained, &text),
                text,
                narration,
                reasoning,
                usage,
                last_request,
                steps,
                verification: Verification::of(&calls),
                checks: checks_of(&calls, stall_noted, history),
                calls,
                repaired_calls: u32::try_from(repairs.len()).unwrap_or(u32::MAX),
                repairs,
                error: None,
                judge,
            });
        }

        hook_continues = 0;
        // Execute the batch. Policy is resolved per call before anything runs,
        // so a denial never reaches a tool. On the last step nothing runs: each
        // call is answered as refused so the record stays well formed.
        let mut repaired: Vec<(String, Resolved)> = Vec::new();
        // A call whose arguments the output limit cut off is answered, not run.
        let cut: Vec<String> = if finish == FinishReason::MaxTokens {
            pending_calls
                .iter()
                .filter(|call| {
                    !serde_json::from_str::<serde_json::Value>(&call.arguments)
                        .is_ok_and(|value| value.is_object())
                })
                .map(|call| call.id.clone())
                .collect()
        } else {
            Vec::new()
        };
        // The turn's results can hold no more than the history keeps in all.
        result_bytes = result_bytes.min(history.tool_result_bytes());
        let (mut results, stalled) = if last_step {
            let refused = pending_calls
                .iter()
                .map(|call| {
                    host.emit(Event::ToolDenied {
                        call: call.clone(),
                        reason: LAST_STEP_REFUSAL.to_owned(),
                    });
                    CallResult {
                        call: call.clone(),
                        output: ToolOutput::failure(LAST_STEP_REFUSAL),
                        executed: false,
                    }
                })
                .collect();
            (refused, None)
        } else {
            execute_batch(
                &pending_calls,
                &cut,
                host,
                history,
                &mut result_bytes,
                &limits,
                &calls,
                &mut repaired,
                &mut watcher,
            )
        };
        // Started once the calls are done, so it takes no time from them.
        watcher.warm();

        // The next request shows a repaired call as it ran, next to its
        // result. A call beside signed reasoning is left as the model sent
        // it, because changing it can invalidate the signature; its result
        // keeps the recorded name and the note says what ran.
        let signed = matches!(host.dialect().name(), "anthropic" | "responses" | "gemini")
            && outcome
                .replay
                .as_deref()
                .is_some_and(|replay| !replay.is_empty());
        let mut recorded_names = std::collections::HashMap::new();
        for (id, resolved) in &repaired {
            let mut shown = None;
            if signed || resolved.intercepted {
                if let Some(from) = &resolved.renamed_from {
                    recorded_names.insert(id.as_str(), from.clone());
                }
            } else {
                let arguments = resolved.arguments.to_string();
                history.rewrite_tool_call(id, &resolved.name, &arguments);
                shown = Some(arguments);
            }
            if !resolved.intercepted {
                let repair = CallRepair::new(id, resolved);
                host.journal(&JournalEntry::Repaired {
                    repair: repair.clone(),
                    arguments: shown,
                });
                repairs.push(repair);
            }
        }

        if !stall_noted && let Some(appended) = note_stall(&mut calls, &mut results) {
            result_bytes = result_bytes.saturating_add(appended);
            stall_noted = true;
            host.note_added("stall");
        }

        for result in &mut results {
            // Where a hook changes the file after the tool, such as a formatter, that
            // is not somebody else's change.
            let own: Vec<Utf8PathBuf> = if result.executed && verify::names_paths(&result.call.name)
            {
                let named = verify::named_paths(&result.call);
                let paths = named.iter().map(|raw| resolved_path(host, raw));
                paths
                    .filter(|path| {
                        Sight::of(path)
                            .is_some_and(|now| history.views.left(path) == Some(now.digest))
                    })
                    .collect()
            } else {
                Vec::new()
            };
            if let Some(effect) = host.post_tool_effect(result) {
                effect.apply(&mut result.output);
            }
            for path in own {
                let now = Sight::of(&path);
                if now.as_ref().map(|now| now.digest) != history.views.left(&path) {
                    if let Some(now) = &now {
                        history.views.follow(&path, now, true);
                    }
                    history.views.leave(&path, now.as_ref());
                }
            }
        }
        let appendix = host
            .step_appendix(history, &results)
            .filter(|appendix| !appendix.text.is_empty());
        if let Some(appendix) = &appendix
            && let Some(last) = results.last_mut()
        {
            last.output.text.push_str("\n\n");
            last.output.text.push_str(&appendix.text);
        }
        // After the appendix, so the newest result is the only text that
        // changes and the cached prefix stays as it was.
        if host.meters_steps()
            && let Some(last) = results.last_mut()
        {
            last.output.text.push_str("\n\n");
            last.output.text.push_str(&meter_line(&Meter {
                step: steps,
                context: last_request.input_tokens,
                usage,
                cost: usage.billed_micros.or(usage.priced_micros),
                elapsed: started.elapsed(),
            }));
        }
        host.step_results(&results);
        let mut result_parts = Vec::new();
        for result in &results {
            let id = match rune_core::id::ToolCallId::new(result.call.id.clone()) {
                Ok(id) => id,
                Err(err) => fail!(err),
            };
            result_parts.push(ContentPart::ToolResult {
                id,
                name: recorded_names
                    .get(result.call.id.as_str())
                    .cloned()
                    .unwrap_or_else(|| result.call.name.clone()),
                content: result.output.render(),
                is_error: result.output.is_error,
            });
            result_parts.extend(host.tool_attachments(result));
        }
        let mut settled_now = false;
        for result in &results {
            let was_settled = history.ledger().settled;
            history.ledger_mut().record(result);
            settled_now |= !was_settled && history.ledger().settled;
        }
        let seq = history.push_tool_results(result_parts);
        if let Some(appendix) = appendix {
            for key in appendix.keys {
                history.mark_delivered(key, seq);
            }
        }
        if settled_now {
            history.set_settled_turn(seq);
        }
        calls.extend(results);
        held.add(&mut calls);

        if last_step {
            settle!(StopReason::StepLimit);
        }

        if let Some((_, message)) = stalled {
            settle!(
                StopReason::Stalled,
                RuneError::new(ErrorCode::LimitExceeded, message)
                    .with_invariant(LimitName::MaxConsecutiveToolFailures.as_str())
            );
        }

        if !cut.is_empty() {
            continuations = continuations.saturating_add(1);
            if continuations > MAX_CONTINUATIONS {
                settle!(StopReason::OutputLimit);
            }
        }

        // A provider error with tool calls in flight still ends the turn after
        // the results are recorded, so nothing is lost.
        if finish == FinishReason::ProviderError {
            record_changes(&mut watcher, &mut calls, history);
            host.emit(Event::Finished {
                reason: StopReason::ProviderFailure,
                usage,
                last_request,
                steps,
            });
            return Ok(TurnOutcome {
                stop_reason: StopReason::ProviderFailure,
                answer: with_check(&explained, &text),
                text,
                narration,
                reasoning,
                usage,
                last_request,
                steps,
                verification: Verification::of(&calls),
                checks: checks_of(&calls, stall_noted, history),
                calls,
                repaired_calls: u32::try_from(repairs.len()).unwrap_or(u32::MAX),
                repairs,
                error: None,
                judge,
            });
        }

        // Drain steering that arrived during the successful request, then
        // continue so the next step sees it.
        if steering_arrived && apply_steering(history, steering, Boundary::AfterFailure, host) {
            explained.clear();
        }
    }
}

/// Times a request that brought no answer is sent again.
const MAX_EMPTY_ANSWERS: u32 = 2;

/// Bytes of result text a turn keeps beside its history.
const HELD_RESULTS_BYTES: usize = 1024 * 1024;

/// Bytes an old result keeps: its first line, which says what it was.
const OLD_RESULT_BYTES: usize = 256;

/// Gives back the memory of results a turn is done with. They are in the history
/// as long as the model needs them and in the session's log, and a turn of
/// thousands of steps would hold them all once more until it ends.
#[derive(Default)]
struct HeldResults {
    /// Calls counted so far.
    counted: usize,
    /// Calls whose result was cut.
    cut: usize,
    bytes: usize,
}

impl HeldResults {
    fn add(&mut self, calls: &mut [CallResult]) {
        for call in calls.iter().skip(self.counted) {
            self.bytes = self.bytes.saturating_add(call.output.text.len());
        }
        self.counted = calls.len();
        while self.bytes > HELD_RESULTS_BYTES
            && let Some(call) = calls.get_mut(self.cut)
        {
            let text = &mut call.output.text;
            self.bytes = self.bytes.saturating_sub(text.len());
            text.truncate(cut_bytes(text, OLD_RESULT_BYTES).len());
            text.shrink_to_fit();
            call.output.image = None;
            self.cut = self.cut.saturating_add(1);
        }
    }
}

/// Reads a call that a local server failed to parse and handed back as text as
/// the call it is, rather than ending the turn on it. Returns true when it may
/// as well be an example, which is asked about unless it was `asked` already.
///
/// The services in the provider table parse the calls of their models, so what
/// is text there is an answer. So is a call the model was given to read before.
fn take_text_calls(
    outcome: &mut StreamOutcome,
    host: &dyn Host,
    history: &History,
    asked: bool,
) -> bool {
    use rune_net::message::Role;

    let Some(written) = crate::text_calls::find(outcome, &host.tools()) else {
        return false;
    };
    if rune_net::providers::is_hosted(&host.endpoint().base_url) {
        return false;
    }
    let given = history
        .turns()
        .iter()
        .filter(|turn| turn.role != Role::Assistant)
        .flat_map(|turn| &turn.parts)
        .any(|part| match part {
            ContentPart::Text { text } | ContentPart::ToolResult { content: text, .. } => {
                written.repeats(text)
            }
            _ => false,
        });
    if given {
        return false;
    }
    // A server that parsed a call of this model can parse the next.
    let origin = request_origin(host);
    let parsed = history
        .turns()
        .iter()
        .filter(|turn| turn.origin.as_ref() == Some(&origin))
        .flat_map(|turn| &turn.parts)
        .any(|part| {
            matches!(part, ContentPart::ToolCall { id, .. }
                if !id.as_str().starts_with(crate::text_calls::ID_PREFIX))
        });
    if !asked && (written.unclear || parsed) {
        return true;
    }
    written.apply(outcome);
    false
}

/// Joins an answer and what a later check of it reported. A reply that says
/// the first again stands alone.
fn with_check(answer: &str, report: &str) -> String {
    if answer.trim().is_empty() || report.contains(answer.trim()) {
        return report.to_owned();
    }
    if report.trim().is_empty() {
        return answer.to_owned();
    }
    format!("{}\n\n{}", answer.trim_end(), report.trim_start())
}

/// Tells the model of work that ended since the last request, each as a user
/// turn of its own, and records the files it changed.
fn take_arrivals(
    late: &dyn LateWork,
    history: &mut History,
    host: &dyn Host,
    calls: &mut Vec<CallResult>,
    watcher: &mut Watcher,
) {
    // Its changes are not the last command's.
    record_changes(watcher, calls, history);
    let arrivals = late.take();
    let cap = host.limits().get_usize(LimitName::MaxToolResultBytes);
    for Arrival { name, output } in arrivals {
        note_brought_back(watcher, host, &output);
        let output = redact_output(output, host);
        let text = bound_result(output.render(), cap);
        push_user_note(
            history,
            host,
            "child_result",
            &format!("<child_result name=\"{name}\">\n{text}\n</child_result>"),
        );
        let result = CallResult {
            call: PreparedCall {
                id: name,
                name: "subagent".to_owned(),
                arguments: ARRIVED.to_owned(),
            },
            output,
            executed: true,
        };
        history.ledger_mut().record(&result);
        calls.push(result);
    }
}

/// Adds the finished comparisons to the calls they were made for, waiting for
/// the one still running. The history already holds the results, which say
/// nothing of this, so no earlier message changes.
fn record_changes(watcher: &mut Watcher, calls: &mut [CallResult], history: &mut History) {
    for (id, changes) in watcher.take() {
        if let Some(call) = calls.iter_mut().rev().find(|call| call.call.id == id) {
            call.output.changes = Some(Box::new(changes));
            history.ledger_mut().record_changes(call);
        }
    }
    history.views.note_others(|path| watcher.by_command(path));
}

/// Refuses another provider request once the objective budget is exhausted.
pub fn check_objective_budget(host: &dyn Host) -> Result<()> {
    if host.objective_tokens_remaining() == Some(0) {
        return Err(RuneError::new(
            ErrorCode::LimitExceeded,
            "the active objective exhausted its token budget",
        )
        .with_invariant("objective_token_budget"));
    }
    Ok(())
}

/// Accounting for one provider attempt, shared with context summarization.
/// Missing counts use rounded-up request/output bytes divided by four. Cache
/// details are added only for dialects that exclude them from input totals;
/// reasoning details already included in output are not added again.
#[derive(Debug)]
pub struct ObjectiveAccounting {
    input_estimate: Option<u64>,
    output_bytes: u64,
    argument_bytes: rune_core::SortedMap<rune_core::id::ToolCallId, u64>,
    usage: Usage,
}

impl ObjectiveAccounting {
    /// Checks the budget and narrows an existing output ceiling when applicable.
    pub fn begin(host: &dyn Host, plan: &mut RequestPlan) -> Result<Self> {
        check_objective_budget(host)?;
        let input_estimate = if let Some(remaining) = host.objective_tokens_remaining() {
            host.dialect().validate(plan)?;
            let body = host.dialect().build_request(plan)?;
            let ceiling = ["max_tokens", "max_completion_tokens", "max_output_tokens"]
                .iter()
                .find_map(|key| body.get(key).and_then(serde_json::Value::as_u64));
            plan.max_output_tokens = Some(
                plan.max_output_tokens
                    .or(ceiling)
                    .map_or(remaining, |cap| cap.min(remaining)),
            );
            let body = host.dialect().build_request(plan)?;
            let bytes = serde_json::to_vec(&body)
                .map_err(|err| RuneError::new(ErrorCode::Internal, err.to_string()))?
                .len() as u64;
            Some(
                bytes
                    .div_ceil(crate::tokens::DEFAULT_BYTES_PER_TOKEN)
                    .max(1),
            )
        } else {
            None
        };
        Ok(Self {
            input_estimate,
            output_bytes: 0,
            argument_bytes: rune_core::SortedMap::new(),
            usage: Usage::default(),
        })
    }

    /// Tracks partial counts even when the transport later fails or is cancelled.
    pub fn observe(&mut self, event: &rune_net::stream::ProviderEvent) {
        use rune_net::stream::ProviderEvent;
        if self.input_estimate.is_none() {
            return;
        }
        match event {
            ProviderEvent::Usage(usage) => self.usage = self.usage.merge_max(*usage),
            ProviderEvent::TextDelta { delta } | ProviderEvent::ReasoningDelta { delta } => {
                self.output_bytes = self.output_bytes.saturating_add(delta.len() as u64);
            }
            ProviderEvent::ToolCallStart { name, .. } => {
                self.output_bytes = self.output_bytes.saturating_add(name.len() as u64);
            }
            ProviderEvent::ToolCallDelta { id, delta } => {
                let bytes = self.argument_bytes.entry(id.clone()).or_default();
                *bytes = bytes.saturating_add(delta.len() as u64);
                self.output_bytes = self.output_bytes.saturating_add(delta.len() as u64);
            }
            ProviderEvent::ToolCallEnd { id, arguments } => {
                let streamed = self.argument_bytes.remove(id).unwrap_or(0);
                self.output_bytes = self
                    .output_bytes
                    .saturating_add((arguments.len() as u64).saturating_sub(streamed));
            }
            _ => {}
        }
    }

    /// Persists the charge before the next request or tool execution.
    pub fn finish(self, host: &dyn Host, reported: Option<Usage>) -> Result<()> {
        // An offline refusal never reached a provider and consumes no tokens.
        // A loopback server is still reached offline, so its use is counted.
        if host.endpoint().offline && !transport::is_loopback_url(&host.endpoint().base_url) {
            return Ok(());
        }
        let Some(input_estimate) = self.input_estimate else {
            return Ok(());
        };
        let usage = self.usage.merge_max(reported.unwrap_or_default());
        // Every dialect reports the whole prompt as input, cached parts
        // included, so the cache counts are not added again.
        let input = usage.input_tokens.unwrap_or(input_estimate);
        // Every dialect includes reasoning in its output count.
        let output = usage.output_tokens.unwrap_or_else(|| {
            self.output_bytes
                .div_ceil(crate::tokens::DEFAULT_BYTES_PER_TOKEN)
        });
        host.account_objective_tokens(input.saturating_add(output))
    }
}

/// Returns what can be kept from a stream cut before it ended.
///
/// Complete calls are kept and the calls that never ended are dropped. A cut
/// with neither a complete call nor any text keeps nothing, so the request is
/// retried.
fn kept_from_cut(err: &rune_net::error::NetError) -> Option<StreamOutcome> {
    use rune_net::error::FailureKind;
    use rune_net::stream::ProviderEvent;

    if !matches!(
        err.kind(),
        FailureKind::IncompleteStream
            | FailureKind::Network
            | FailureKind::Timeout
            | FailureKind::Unreachable
    ) {
        return None;
    }
    let partial = err.partial()?;
    let ended: Vec<&rune_core::id::ToolCallId> = partial
        .events
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::ToolCallEnd { id, .. } => Some(id),
            _ => None,
        })
        .collect();
    let events: Vec<ProviderEvent> = partial
        .events
        .iter()
        .filter(|event| match event {
            ProviderEvent::ToolCallStart { id, .. } | ProviderEvent::ToolCallDelta { id, .. } => {
                ended.contains(&id)
            }
            _ => true,
        })
        .cloned()
        .collect();
    let finish = if !ended.is_empty() {
        FinishReason::ToolCalls
    } else if !partial.text().trim().is_empty() {
        FinishReason::Stop
    } else {
        return None;
    };
    Some(StreamOutcome {
        events,
        usage: partial.usage,
        replay: partial.replay.clone(),
        origin: None,
        refusal: None,
        finish: Some(finish),
        interrupted: true,
        reasoning_refused: false,
    })
}

/// The `dialect:model` a request goes to, recorded with the turn it produces.
/// With a named account it is `dialect@account:model`.
fn request_origin(host: &dyn Host) -> String {
    format!(
        "{}{}:{}",
        host.dialect().reasoning_source(),
        host.endpoint().account,
        host.model()
    )
}

/// Notes in the conversation, and in the journal, the effort of the request that
/// is about to be sent, for a model that takes a new one without a new start.
pub(crate) fn note_effort(host: &dyn Host, history: &mut History) {
    let (compat, traits) = host.compat(&host.model());
    let effort = host.effort();
    if traits.effort_inside(&compat, effort).is_some()
        && let Some(entry) =
            history.follow_effort(effort, |effort| traits.effort_inside(&compat, effort))
    {
        host.journal(&entry);
    }
}

/// Builds the next request from `history` as the loop sends it, before the
/// host prepares it.
pub fn request_plan(host: &dyn Host, history: &mut History) -> RequestPlan {
    let mut plan = RequestPlan::new(host.model());
    plan.instructions = host.instructions();
    plan.stable_instructions_len = host.stable_instructions_len();
    plan.messages = history.to_messages();
    (plan.compat, plan.traits) = host.compat(&plan.model);
    plan.origin = request_origin(host);
    plan.tools = host.tools();
    plan.tool_choice = if plan.tools.is_empty() {
        ToolChoice::None
    } else {
        ToolChoice::Auto
    };
    plan.parallel_tool_calls = host.limits().get(LimitName::ParallelToolCalls).value() != Some(1);
    plan.effort = host.effort();
    let temperature = host.temperature();
    if rune_net::compat::accepts_sampling(&plan.traits, plan.effort, &plan.compat) {
        plan.sampling = plan.traits.sampling;
        if temperature.is_some() {
            plan.sampling.temperature = temperature;
        }
    } else if temperature.is_some() && history.notice_temperature_once() {
        host.emit(Event::Notice {
            text: format!(
                "temperature is not sent to {}: it does not accept one",
                plan.model
            ),
        });
    }
    if host.dialect().capabilities().requires_output_ceiling {
        plan.max_output_tokens = host
            .max_output_tokens()
            .map(|known| known.min(MAX_REQUESTED_OUTPUT_TOKENS));
    }
    plan.fast_mode = host.fast_mode();
    plan.provider_order = host.provider_order();
    plan.provider_strict = host.provider_strict();
    plan.cache_key = host.cache_key();
    plan.conversation = host.conversation();
    plan.reasoning_summary = !history.reasoning_summary_refused();
    plan
}

/// Streams a request, retrying a transient failure within a bounded budget.
///
/// Applies queued steering before rebuilding a retry request. Returns the
/// outcome together with a flag saying whether steering is queued after the
/// successful attempt, for the caller to apply at the next boundary, and the
/// measure of the request that succeeded.
///
/// `extra_user` is added to the request only, never to `history`, with tools
/// left listed but not callable. `quiet` hides the request from the host's
/// stream: the answer already shown stays, and steering waits for the turn.
#[allow(clippy::too_many_arguments)]
fn stream_with_retry(
    client: &dyn Fetch,
    host: &dyn Host,
    history: &mut History,
    step: u32,
    last_step: bool,
    timeouts: transport::RequestTimeouts,
    max_attempts: usize,
    cancellation: &Cancellation,
    cut_continuations: &mut u8,
    extra_user: Option<&str>,
    effort_override: Option<Effort>,
    quiet: bool,
) -> Result<(StreamOutcome, bool, crate::tokens::Measure)> {
    let steering = host.steering();
    let mut attempt = 0_usize;
    let retry_policy = host.retry_policy(max_attempts);
    let mut retry_state = RetryState::default();
    // Resends after compacting for an overflow, which do not use up the
    // provider attempts: the request changed, it did not fail transiently.
    let mut overflow_compactions = 0_usize;
    // Waits for a limit to reset, which do not use up the attempts either.
    let mut limit_waits = 0_usize;
    if let Some(until) = host.limit_wait().and_then(LimitWait::take_agreed) {
        wait_for_limit(host, step, until, cancellation)?;
        limit_waits = 1;
    }

    loop {
        cancellation.check()?;

        check_objective_budget(host)?;
        if (attempt > 0 || limit_waits > 0) && !quiet {
            host.emit(Event::StepRestarted { step });
            // Include corrections from the failed stream or retry delay before
            // constructing the plan and preparing its context.
            apply_steering(history, steering, Boundary::AfterFailure, host);
        }
        attempt = attempt.saturating_add(1);

        note_effort(host, history);
        let mut plan = request_plan(host, history);
        if last_step {
            plan.tool_choice = ToolChoice::None;
        }
        // A summary made for the request can reach the limit as well.
        if let Err(err) = host.prepare_request(history, &mut plan, client) {
            let Some(until) = until_reset(host, &err, limit_waits) else {
                return Err(err);
            };
            wait_for_limit(host, step, until, cancellation)?;
            limit_waits = limit_waits.saturating_add(1);
            continue;
        }
        let encoded = host.take_encoded_request();
        cancellation.check()?;
        // Added after preparation, which can rebuild the messages.
        if let Some(text) = extra_user {
            plan.messages.push(Message::user(text));
            plan.tool_choice = ToolChoice::None;
            // The schema is of the turn's answer, not of what is asked here.
            plan.output_schema = None;
        }
        if let Some(effort) = effort_override {
            plan.effort = effort;
            if !rune_net::compat::accepts_sampling(&plan.traits, plan.effort, &plan.compat) {
                plan.sampling = rune_net::compat::Sampling::default();
            }
        }
        // An active objective caps the output tokens here, and an extra
        // message changes the request, so the host's serialization no longer
        // matches it.
        let encoded =
            encoded.filter(|_| extra_user.is_none() && host.objective_tokens_remaining().is_none());
        let mut accounting = ObjectiveAccounting::begin(host, &mut plan)?;
        let measure = match &encoded {
            Some(body) => crate::tokens::measure_body(body.as_bytes(), &plan),
            None => crate::tokens::measure(host.dialect(), &plan)?,
        };

        // Each event is handed to the host as it is decoded, so text appears
        // while it is being produced rather than once the response has ended.
        // A retry re-sends the request, so the host is told the step restarted
        // and the partial text of the failed attempt is dropped.
        let mut reported = Usage::default();
        let mut observe = |event: &rune_net::stream::ProviderEvent| {
            accounting.observe(event);
            match event {
                rune_net::stream::ProviderEvent::Usage(usage) => {
                    reported = reported.merge_max(*usage);
                }
                rune_net::stream::ProviderEvent::TextDelta { delta } if !quiet => {
                    host.emit(Event::TextDelta {
                        delta: delta.clone(),
                    });
                }
                rune_net::stream::ProviderEvent::ReasoningDelta { delta } if !quiet => {
                    host.emit(Event::ReasoningDelta {
                        delta: delta.clone(),
                    });
                }
                _ => {}
            }
        };

        let response = transport::stream_completion_encoded(
            client,
            &host.endpoint(),
            host.dialect(),
            &plan,
            encoded,
            timeouts,
            &|| cancellation.is_cancelled(),
            &mut observe,
        );
        host.attempt_finished();
        // What a cut stream produced is kept rather than produced again, a
        // limited number of times in a row.
        let response = match response {
            Err(err)
                if *cut_continuations < MAX_CUT_CONTINUATIONS && !cancellation.is_cancelled() =>
            {
                match kept_from_cut(&err) {
                    Some(kept) => {
                        *cut_continuations = cut_continuations.saturating_add(1);
                        host.emit(Event::Notice {
                            text: CUT_NOTICE.to_owned(),
                        });
                        Ok(kept)
                    }
                    None => Err(err),
                }
            }
            other => other,
        };
        if response.is_err() && !reported.is_empty() {
            reported.priced_micros = host.step_cost(None, &plan.model, &reported);
            host.request_cut(&reported);
        }
        accounting.finish(host, response.as_ref().ok().map(|outcome| outcome.usage))?;
        match response {
            Ok(mut outcome) => {
                outcome.usage.priced_micros = host.step_cost(None, &plan.model, &outcome.usage);
                outcome.origin = Some(plan.origin);
                if outcome.reasoning_refused {
                    history.forget_reasoning();
                    let at = u64::try_from(history.len()).unwrap_or(u64::MAX);
                    host.journal(&JournalEntry::ReasoningDropped { at });
                }
                if attempt > 1 {
                    host.emit(Event::ProviderRetryFinished { step });
                }
                return Ok((outcome, !steering.is_empty(), measure));
            }
            Err(err) => {
                if plan.reasoning_summary && summary_refused(&err) {
                    // Sent again at once without summaries, which does not
                    // use up a provider attempt.
                    history.refuse_reasoning_summary();
                    host.emit(Event::Notice {
                        text: SUMMARY_REFUSED_NOTICE.to_owned(),
                    });
                    attempt = attempt.saturating_sub(1);
                    continue;
                }
                if err.kind() == rune_net::error::FailureKind::ContextTooLong {
                    let (rejected_tokens, _) = crate::tokens::estimate_input(
                        measure,
                        history.anchor(),
                        host.dialect().name(),
                        &plan.model,
                    );
                    // A refusal with an empty body is an overflow only for a
                    // request that could be one. Otherwise compacting would
                    // discard context for nothing, and the window learned from
                    // the request would shrink every later one.
                    if err.overflow_is_inferred()
                        && host
                            .context_window()
                            .is_some_and(|window| rejected_tokens < window / 2)
                    {
                        return Err(err.to_rune_error().with_hint(EMPTY_REFUSAL_HINT));
                    }
                    if let Some(percent) = OVERFLOW_TARGETS.get(overflow_compactions).copied() {
                        let model = host.model();
                        let target_tokens = rejected_tokens.saturating_mul(percent) / 100;
                        history.learn_window_bound(&model, rejected_tokens);
                        host.observed_overflow(&model, rejected_tokens);
                        let reason = CompactReason::Overflow {
                            rejected_tokens,
                            target_tokens,
                        };
                        if host.compact_now(history, client, reason)? {
                            // The loop top reports the restart and rebuilds the
                            // request from the shortened history.
                            overflow_compactions = overflow_compactions.saturating_add(1);
                            continue;
                        }
                    }
                    return Err(err.to_rune_error().with_hint(OVERFLOW_HINT));
                }
                let ended = match retry_policy.decide(&mut retry_state, &err) {
                    Decision::Wait(delay)
                        if retry::outlasts(&err, delay)
                            && (host.limit_wait().is_some()
                                || !host.other_providers().is_empty()) =>
                    {
                        rune_net::error::as_limit(err.to_rune_error())
                    }
                    Decision::Wait(delay) => {
                        check_objective_budget(host)?;
                        let now = std::time::SystemTime::now();
                        host.emit(Event::ProviderRetry {
                            step,
                            next_attempt: attempt.saturating_add(1),
                            max_attempts,
                            delay,
                            retry_at: now.checked_add(delay).unwrap_or(now),
                            kind: err.retry_name(),
                        });
                        retry::wait(delay, cancellation)?;
                        continue;
                    }
                    Decision::Stop => err.to_rune_error(),
                    Decision::TooLong(requested) => {
                        let seconds = requested.as_millis().div_ceil(1000);
                        let hint = format!(
                            "the provider asked to wait {seconds} s, longer than this run allows"
                        );
                        let failed = err.to_rune_error();
                        if retry::outlasts(&err, retry::LASTING) {
                            rune_net::error::as_limit(failed)
                        } else {
                            failed
                        }
                        .with_hint(hint)
                    }
                };
                let Some(until) = until_reset(host, &ended, limit_waits) else {
                    return Err(ended);
                };
                wait_for_limit(host, step, until, cancellation)?;
                limit_waits = limit_waits.saturating_add(1);
                retry_state = RetryState::default();
            }
        }
    }
}

/// Until when the host waits after `error`, when it is a limit it waits for.
/// `waits` counts the waits the request already had.
fn until_reset(host: &dyn Host, error: &RuneError, waits: usize) -> Option<std::time::SystemTime> {
    host.limit_wait()?.plan(error, waits)
}

/// Waits for a limit to reset, telling the host before and after.
fn wait_for_limit(
    host: &dyn Host,
    step: u32,
    until: std::time::SystemTime,
    cancellation: &Cancellation,
) -> Result<()> {
    let Some(limit) = host.limit_wait() else {
        return Ok(());
    };
    check_objective_budget(host)?;
    let before = limit.waited();
    host.emit(Event::LimitWait { step, until });
    let ended = limit.wait(until, cancellation);
    host.emit(Event::LimitWaitEnded {
        step,
        waited: limit.waited().saturating_sub(before),
    });
    ended
}

/// One decoded verdict of the goal judge.
#[derive(Clone, PartialEq, Eq, Debug)]
struct JudgeVerdict {
    status: String,
    reason: String,
    next: String,
}

/// Builds the judge's question from the objective and the harness record.
fn judge_prompt(objective: &str, calls: &[CallResult], stall_noted: bool) -> String {
    let last_check = verify::summarize(calls, stall_noted)
        .last_check
        .map_or_else(String::new, |record| {
            let outcome = if record.passed { "passed" } else { "failed" };
            format!("; last check `{}` {outcome}", record.command)
        });
    // Later placeholders go first, so text put in cannot be taken for one.
    JUDGE_PROMPT
        .replacen("{last_check}", &last_check, 1)
        .replacen("{verdict}", Verification::of(calls).as_str(), 1)
        .replacen("{objective}", objective, 1)
}

/// Returns `text` cut to at most `limit` bytes, on a character boundary.
fn cut_bytes(text: &str, limit: usize) -> &str {
    let mut end = limit.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    text.get(..end).unwrap_or_default()
}

/// Reads the judge's reply, or returns `None` for one that gives no verdict.
fn parse_judge_reply(text: &str) -> Option<JudgeVerdict> {
    let value = text
        .find('{')
        .zip(text.rfind('}'))
        .and_then(|(start, end)| text.get(start..=end))
        .and_then(|object| serde_json::from_str::<serde_json::Value>(object).ok())
        .filter(|value| {
            matches!(
                value.get("status").and_then(serde_json::Value::as_str),
                Some("done" | "continue" | "blocked")
            )
        })?;
    let field = |name: &str| {
        let text = value
            .get(name)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        cut_bytes(text.trim(), JUDGE_TEXT_BYTES).to_owned()
    };
    Some(JudgeVerdict {
        status: field("status"),
        reason: field("reason"),
        next: field("next"),
    })
}

/// Words the note that resumes the turn with the judge's next step.
fn judge_continue_note(reason: &str, next: &str) -> String {
    let next = if next.is_empty() {
        JUDGE_DEFAULT_NEXT
    } else {
        next
    };
    // Later placeholders go first, so text put in cannot be taken for one.
    JUDGE_CONTINUE
        .replacen("{next}", next, 1)
        .replacen("{reason}", reason, 1)
}

/// Returns the effort a judge request overrides, if any.
///
/// Another effort than the session's would empty the cache at Anthropic and
/// wherever it is part of what the model reads first, so there the judge keeps it.
/// Not on a model that reads everything anew because the judge may call no tool.
pub(crate) fn judge_effort(host: &dyn Host) -> Option<Effort> {
    let (compat, traits) = host.compat(&host.model());
    let kept = host.dialect().name() == rune_net::anthropic::NAME
        || (traits.effort_heads_prompt(&compat) && !traits.tool_choice_heads_prompt());
    (!kept).then(|| host.lowest_effort())
}

/// Asks the judge on the conversation as it stands, once more when the first
/// reply cannot be read. Returns the verdict, what it used and the requests made.
#[allow(clippy::too_many_arguments)]
fn ask_judge(
    client: &dyn Fetch,
    host: &dyn Host,
    history: &mut History,
    prompt: &str,
    step: u32,
    timeouts: transport::RequestTimeouts,
    max_attempts: usize,
    cancellation: &Cancellation,
) -> Result<(JudgeVerdict, Usage, u32)> {
    let mut spent = Usage::default();
    let again = format!("{prompt}{JUDGE_AGAIN}");
    for (asked, question) in [(1, prompt), (2, again.as_str())] {
        // A cut reply cannot be decoded, so it is sent again rather than kept.
        let mut cuts = MAX_CUT_CONTINUATIONS;
        let sent = stream_with_retry(
            client,
            host,
            history,
            step,
            false,
            timeouts,
            max_attempts,
            cancellation,
            &mut cuts,
            Some(question),
            judge_effort(host),
            true,
        );
        let outcome = match sent {
            Ok((outcome, _, _)) => outcome,
            // What the first request used is known, and a cancellation is told.
            Err(err) if asked == 1 || err.code() == ErrorCode::Cancelled => return Err(err),
            Err(_) => return Ok((unreadable(), spent, asked)),
        };
        spent = spent.merge_sum(outcome.usage);
        if let Some(verdict) = parse_judge_reply(&outcome.text()) {
            return Ok((verdict, spent, asked));
        }
    }
    Ok((unreadable(), spent, 2))
}

/// The verdict when the judge gave none.
fn unreadable() -> JudgeVerdict {
    JudgeVerdict {
        status: "failed".to_owned(),
        reason: JUDGE_UNREADABLE.to_owned(),
        next: String::new(),
    }
}

/// Most `subagent` calls run together in one group.
pub const MAX_PARALLEL_CHILDREN: usize = 4;

/// Splits the concurrent prefix into the groups that run together, in order:
/// each holds at most `width` calls and at most `MAX_PARALLEL_CHILDREN` calls
/// named `subagent`.
#[cfg(not(target_family = "wasm"))]
fn parallel_groups(calls: &[PreparedCall], width: usize) -> Vec<&[PreparedCall]> {
    let mut groups = Vec::new();
    let mut start = 0_usize;
    let mut children = 0_usize;
    for (index, call) in calls.iter().enumerate() {
        let child = call.name == "subagent";
        let full = index.saturating_sub(start) >= width;
        if index > start && (full || (child && children >= MAX_PARALLEL_CHILDREN)) {
            groups.push(&calls[start..index]);
            start = index;
            children = 0;
        }
        if child {
            children = children.saturating_add(1);
        }
    }
    if start < calls.len() {
        groups.push(&calls[start..]);
    }
    groups
}

/// Tells a headless run that a question at the end will not be answered.
const QUESTION_NUDGE: &str = "<harness_check>Nobody can answer in this run. Decide, state the \
assumption in one line, and continue the work.</harness_check>";

/// Shown once when the provider will not return reasoning summaries.
pub const SUMMARY_REFUSED_NOTICE: &str =
    "reasoning summaries are not available for this organization; continuing without them";

/// Whether a refused request was refused for asking for reasoning summaries,
/// which some organizations must be verified to receive.
fn summary_refused(err: &rune_net::error::NetError) -> bool {
    if err.kind() != rune_net::error::FailureKind::InvalidRequest {
        return false;
    }
    let message = err.message().to_ascii_lowercase();
    message.contains("verified") && message.contains("summar")
}

/// Resolves and executes a batch of tool calls.
///
/// Native hosts may run independent read-only calls at the front concurrently,
/// within the configured cap. Retained-result reads and everything after the
/// first mutating call run in order, so writes cannot race reads of the same file.
///
/// Every call is answered, including those left unrun by a cancellation, so
/// the history never holds a call without its result. A conversation in that
/// state cannot form another request.
#[allow(clippy::too_many_arguments)]
fn execute_batch(
    calls: &[PreparedCall],
    cut: &[String],
    host: &dyn Host,
    history: &mut History,
    result_bytes: &mut usize,
    limits: &BudgetSet,
    previous: &[CallResult],
    repaired: &mut Vec<(String, Resolved)>,
    watcher: &mut Watcher,
) -> (Vec<CallResult>, Option<(PreparedCall, String)>) {
    let mut results = Vec::with_capacity(calls.len());
    let mut cancelled = false;
    // The call that stalled the run and why; everything after it is answered unrun.
    let mut stalled: Option<(PreparedCall, String)> = None;
    let failure_limit = limits.get(LimitName::MaxConsecutiveToolFailures).value();
    let offered = host.tools();
    let turn_cap = limits.get_usize(LimitName::MaxTurnResultBytes);
    let retains = host.retains_results();
    let tool_cap = usize::try_from(window_result_bytes(
        limits.get_bytes(LimitName::MaxToolResultBytes),
        host.context_window(),
    ))
    .unwrap_or(usize::MAX);
    // Only the initial independent reads may overlap. Retained-result reads
    // depend on earlier spills and on the exact remaining budget, so flush the
    // prefix before them and keep the rest of the batch sequential.
    // `off` still respects the documented hard concurrency ceiling.
    #[cfg(not(target_family = "wasm"))]
    let width = limits.get_usize(LimitName::ParallelToolCalls).clamp(1, 64);
    #[cfg(not(target_family = "wasm"))]
    let parallel_prefix = if width > 1 {
        calls
            .iter()
            .take_while(|call| {
                call.name != "read_tool_result" && host.concurrent_tool_host(&call.name).is_some()
            })
            .count()
    } else {
        0
    };
    // Adjacent duplicates must see the preceding result before they can run.
    // Keep those and the remaining calls in order, while other reads overlap.
    // A repeat must see the earlier result before it can be answered from it.
    #[cfg(not(target_family = "wasm"))]
    let parallel_prefix = (1..parallel_prefix)
        .find(|&index| {
            calls[..index]
                .iter()
                .any(|earlier| identical_call(earlier, &calls[index]))
        })
        .unwrap_or(parallel_prefix);
    #[cfg(target_family = "wasm")]
    let parallel_prefix = 0;

    // A child may bring changes back, which are not the last command's.
    #[cfg(not(target_family = "wasm"))]
    if calls[..parallel_prefix]
        .iter()
        .any(|call| call.name == "subagent")
    {
        watcher.settle();
    }
    #[cfg(not(target_family = "wasm"))]
    for group in parallel_groups(&calls[..parallel_prefix], width) {
        let group_results = std::thread::scope(|scope| {
            let mut pending = Vec::with_capacity(group.len());
            for (index, call) in group.iter().enumerate() {
                let view = guard_view(call, &offered);
                // Later calls in this group differ from their predecessor,
                // so they cannot extend an existing failure streak.
                let blocked = if let Some(result) = cut_call(call, cut, host) {
                    Some(result)
                } else if stalled.is_some() {
                    Some(stopped_call(call, host))
                } else if index == 0 {
                    guard_result(
                        failure_guard(&view, host, previous, &results, failure_limit, cancelled),
                        &view,
                        &mut stalled,
                    )
                } else {
                    None
                };
                let blocked = blocked
                    .or_else(|| repeat_guard(&view, host, history, previous, &results, cancelled))
                    .or_else(|| {
                        guard_result(
                            loop_guard(&view, host, previous, &results, cancelled),
                            &view,
                            &mut stalled,
                        )
                    });
                let prepared = match blocked {
                    Some(result) => Err(result),
                    None => prepare_call(
                        call,
                        host,
                        &offered,
                        &mut cancelled,
                        tool_cap,
                        repaired,
                        false,
                    ),
                };
                let execution = match prepared {
                    Ok(Cleared {
                        call,
                        arguments,
                        context,
                        note,
                    }) => {
                        let executor = host.concurrent_tool_host(&call.name);
                        let name = call.name.clone();
                        let worker = scope.spawn(move || {
                            let started = Instant::now();
                            let execution = caught(&name, || {
                                let executor = executor.ok_or_else(|| {
                                    RuneError::new(ErrorCode::Internal, "read executor disappeared")
                                })?;
                                executor.cancellation().check()?;
                                context.check_cancelled()?;
                                executor.execute_with_context(&name, &arguments, &context)
                            });
                            (execution, started.elapsed())
                        });
                        (call, note, worker)
                    }
                    Err(result) => {
                        pending.push(Err(result));
                        continue;
                    }
                };
                pending.push(Ok(execution));
            }
            pending
                .into_iter()
                .map(|pending| match pending {
                    Err(result) => result,
                    Ok((call, note, worker)) => {
                        let (execution, elapsed) = worker.join().unwrap_or_else(|payload| {
                            (Err(panicked(&call.name, payload.as_ref())), Duration::ZERO)
                        });
                        let result = finish_call(&call, host, execution, elapsed, &mut cancelled);
                        with_note(result, note.as_deref())
                    }
                })
                .collect::<Vec<_>>()
        });
        for result in group_results {
            note_brought_back(watcher, host, &result.output);
            retain_result(
                result,
                host,
                history,
                retains,
                result_bytes,
                turn_cap,
                tool_cap,
                &mut results,
            );
        }
    }
    for call in &calls[parallel_prefix..] {
        let view = guard_view(call, &offered);
        let cap = turn_cap.saturating_sub(*result_bytes).min(tool_cap);
        let blocked = if let Some(result) = cut_call(call, cut, host) {
            Some(result)
        } else if stalled.is_some() {
            Some(stopped_call(call, host))
        } else {
            guard_result(
                failure_guard(&view, host, previous, &results, failure_limit, cancelled),
                &view,
                &mut stalled,
            )
        };
        let result = blocked
            .or_else(|| repeat_guard(&view, host, history, previous, &results, cancelled))
            .or_else(|| {
                guard_result(
                    loop_guard(&view, host, previous, &results, cancelled),
                    &view,
                    &mut stalled,
                )
            })
            .or_else(|| {
                overwrite_guard(&view, host, history).map(|output| {
                    host.emit(Event::ToolDenied {
                        call: view.as_ref().clone(),
                        reason: output.text.clone(),
                    });
                    CallResult {
                        call: view.as_ref().clone(),
                        output,
                        executed: false,
                    }
                })
            })
            .unwrap_or_else(|| {
                execute_call(
                    call,
                    host,
                    &offered,
                    &mut cancelled,
                    history,
                    cap,
                    tool_cap,
                    repaired,
                    watcher,
                )
            });
        retain_result(
            result,
            host,
            history,
            retains,
            result_bytes,
            turn_cap,
            tool_cap,
            &mut results,
        );
    }
    (results, stalled)
}

/// Answers a call the output limit cut off inside its arguments.
fn cut_call(call: &PreparedCall, cut: &[String], host: &dyn Host) -> Option<CallResult> {
    if !cut.contains(&call.id) {
        return None;
    }
    host.emit(Event::ToolDenied {
        call: call.clone(),
        reason: "cut at the output limit".to_owned(),
    });
    Some(CallResult {
        call: call.clone(),
        output: ToolOutput::failure(CUT_CALL_NOTE),
        executed: false,
    })
}

/// Call IDs identify requests, not the operation being repeated.
fn identical_call(left: &PreparedCall, right: &PreparedCall) -> bool {
    left.name == right.name && left.arguments == right.arguments
}

/// Opens the answer given in place of a repeated read.
pub const REPEAT_MARKER: &str = "[unchanged since call ";

/// Answers a read-only call that repeats an earlier successful one.
///
/// It applies within this turn, only when no call that could change anything
/// ran since, and only while the earlier result is still in the history. A
/// second repeat runs, so a model that knows of an outside change can still
/// look again. A check is not answered from an earlier result while
/// background work is alive or after any of it started or ended since that
/// result; the background list is shared by every conversation in the
/// process, which errs toward running the check.
fn repeat_guard(
    call: &PreparedCall,
    host: &dyn Host,
    history: &History,
    previous: &[CallResult],
    results: &[CallResult],
    cancelled: bool,
) -> Option<CallResult> {
    if cancelled || host.cancellation().is_cancelled() {
        return None;
    }
    let activity = |name: &str| {
        host.tool_activity(name)
            .unwrap_or_else(|| infer_activity(name))
    };
    let reads =
        |activity: Activity| matches!(activity, Activity::Read | Activity::List | Activity::Search);
    let activity_now = activity(&call.name);
    // A test, build or check command run again with nothing changed since says
    // what it said before, failures included, so it is answered the same way.
    let check = call.name == "shell"
        && shell_run_command(&call.arguments)
            .is_some_and(|command| rune_policy::checks::is_repeatable_check(&command));
    // A retained-result page depends on the remaining budget, not only its arguments.
    if !(reads(activity_now) || check)
        || call.name == "read_tool_result"
        || !host.reads_only_the_workspace(&call.name)
    {
        return None;
    }
    // A server, watcher or background build can change a check's outcome
    // without any call in between.
    let background = check.then(rune_tools::shell::background);
    if background.is_some_and(|(alive, _)| alive > 0) {
        return None;
    }
    // A file read can be checked directly: an identical read of a file whose
    // content is the same as when the earlier result was kept, in this turn or
    // an earlier one, is answered from that result.
    if call.name == "read_file" {
        let repeated_here = previous
            .iter()
            .chain(results)
            .rev()
            .take_while(|result| !(result.executed && identical_call(&result.call, call)))
            .any(|result| identical_call(&result.call, call));
        if repeated_here {
            return None;
        }
        let digest = Sight::of(&file_read(host, &call.arguments)?)?.digest;
        let (id, succeeded) = results
            .iter()
            .rev()
            .find(|result| result.executed && identical_call(&result.call, call))
            .map(|result| (result.call.id.clone(), !result.output.is_error))
            .or_else(|| latest_identical_result(history, call))?;
        if !succeeded || history.read_digest(&id) != Some(digest) {
            return None;
        }
        return Some(repeat_pointer(
            call,
            host,
            &id,
            activity_now,
            "the file is unchanged",
        ));
    }
    let earlier = previous.iter().chain(results).rev().find_map(|result| {
        if identical_call(&result.call, call) {
            if !result.executed && result.output.text.starts_with(REPEAT_MARKER) {
                return Some(None);
            }
            if result.executed && (check || !result.output.is_error) {
                return Some(Some(result));
            }
        }
        let changes = result.executed
            && !reads(activity(&result.call.name))
            && activity(&result.call.name) != Activity::Plan;
        changes.then_some(None)
    })??;
    // A compaction inside the turn may have removed the earlier result.
    let in_batch = results
        .iter()
        .any(|result| result.call.id == earlier.call.id);
    if !in_batch && !result_retained(history, &earlier.call.id) {
        return None;
    }
    if let Some((_, generation)) = background
        && history.check_generation(&earlier.call.id) != Some(generation)
    {
        return None;
    }
    Some(repeat_pointer(
        call,
        host,
        &earlier.call.id,
        activity_now,
        "nothing that changes files has run since",
    ))
}

/// Answers a repeated call with a pointer to the earlier result and reports it.
fn repeat_pointer(
    call: &PreparedCall,
    host: &dyn Host,
    earlier: &str,
    activity: Activity,
    why: &str,
) -> CallResult {
    let output = ToolOutput::success(format!(
        "{REPEAT_MARKER}{earlier}] Same `{}` call as `{earlier}` above, and {why}, so its \
         result still holds. Call it once more only if you have reason to think it changed.",
        call.name
    ));
    host.note_added("repeat");
    host.emit(Event::ToolStarted {
        call: call.clone(),
        activity,
    });
    host.emit(Event::ToolFinished {
        call: call.clone(),
        output: output.clone(),
        elapsed: Duration::ZERO,
    });
    CallResult {
        call: call.clone(),
        output,
        executed: false,
    }
}

/// Returns whether the history still holds a call's result. A result that
/// was replaced by a receipt no longer counts.
fn result_retained(history: &History, id: &str) -> bool {
    if history.is_pruned(id) {
        return false;
    }
    history.turns().iter().any(|turn| {
        turn.parts.iter().any(|part| {
            matches!(part, ContentPart::ToolResult { id: held, .. } if held.to_string() == id)
        })
    })
}

/// Finds the newest identical read with a recorded digest in the history,
/// and whether its result, still held there, succeeded.
fn latest_identical_result(history: &History, call: &PreparedCall) -> Option<(String, bool)> {
    let id = history.turns().iter().rev().find_map(|turn| {
        turn.parts.iter().rev().find_map(|part| match part {
            ContentPart::ToolCall {
                id,
                name,
                arguments,
            } if name == &call.name
                && arguments == &call.arguments
                && history.read_digest(&id.to_string()).is_some() =>
            {
                Some(id.to_string())
            }
            _ => None,
        })
    })?;
    if history.is_pruned(&id) {
        return None;
    }
    history.turns().iter().find_map(|turn| {
        turn.parts.iter().find_map(|part| match part {
            ContentPart::ToolResult {
                id: held, is_error, ..
            } if held.to_string() == id => Some((id.clone(), !is_error)),
            _ => None,
        })
    })
}

/// The file a `read_file` call names.
fn file_read(host: &dyn Host, arguments: &str) -> Option<Utf8PathBuf> {
    let value: serde_json::Value = serde_json::from_str(arguments).ok()?;
    Some(resolved_path(host, value.get("path")?.as_str()?))
}

/// The path a file tool would use for `raw`: resolved like the tools resolve
/// it, else joined to the workspace when relative.
fn resolved_path(host: &dyn Host, raw: &str) -> Utf8PathBuf {
    let context = host.context();
    rune_tools::resolve(&context, raw).map_or_else(
        |_| {
            let path = Utf8Path::new(raw);
            if path.is_absolute() {
                path.to_owned()
            } else {
                context.workspace().join(path)
            }
        },
        |resolved| resolved.path,
    )
}

/// The paths a write, edit or patch changes, as the model wrote them.
fn changed_paths(name: &str, arguments: &serde_json::Value) -> Vec<String> {
    match name {
        "write_file" | "edit_file" => arguments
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
    }
}

/// Longest file looked for in the results of commands: about what one keeps.
const SHOWN_BY_A_COMMAND: u64 = 32 * 1024;

/// Most lines quoted to the model that it has not seen, and their bytes.
const QUOTED_LINES: usize = 60;
const QUOTED_BYTES: usize = 4 * 1024;

/// Answers a `write_file` that would replace what the model has not seen of a file,
/// once: all of it, the lines a read left out, or what somebody else changed since.
///
/// The identical call sent again runs, so a deliberate overwrite costs one
/// extra step and a blind one is caught.
fn overwrite_guard(
    call: &PreparedCall,
    host: &dyn Host,
    history: &mut History,
) -> Option<ToolOutput> {
    if call.name != "write_file" {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(&call.arguments).ok()?;
    let raw = value.get("path")?.as_str()?;
    let path = resolved_path(host, raw);
    let metadata = std::fs::symlink_metadata(&path).ok()?;
    if !metadata.is_file() || metadata.len() == 0 {
        return None;
    }
    let now = Sight::of(&path)?;
    let read = history.views.digest(&path).is_some();
    catch_up(history, &path, &now);
    let difference = history.views.difference(&path).unwrap_or_default();
    if difference.gone == 0
        && !difference.moved
        && (difference.unseen == 0
            // A write that has every line the model has not seen takes none away.
            || read
                && value
                    .get("content")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|content| history.views.keeps_unseen(&path, content)))
    {
        return None;
    }
    if !read {
        history.views.forget(&path);
    }
    // A write policy refuses anyway is left to policy: sending it again would
    // not overwrite anything, so the advice below would be wrong.
    if host.decide_quietly(&call.name, Some(raw)) == Outcome::Deny {
        return None;
    }
    let lines = now.lines().count();
    // An existing test file is refused every time until it has been read:
    // sending the same call again is how a model that has decided to rewrite
    // a test gets past a one-time refusal, and rewriting tests is rarely the
    // task. Any other file is refused once.
    // Judged inside the workspace, so a workspace that itself sits under a
    // directory named like a test folder does not make every file a test.
    let context = host.context();
    let inside = path.strip_prefix(context.workspace()).map_or_else(
        |_| path.file_name().unwrap_or_default().to_owned(),
        |relative| relative.as_str().replace('\\', "/"),
    );
    let test_file = !read && verify::is_test_path(&inside);
    if !test_file && !history.views.refuse(&call.arguments, now.digest) {
        return None;
    }
    let text = if test_file {
        format!(
            "`{raw}` is an existing test file ({lines} lines) that has not been read in this \
             session, so it was not overwritten. Read it before changing it, and change an \
             existing test only when the task asks for that: otherwise make the code pass the \
             test."
        )
    } else if now.large {
        format!(
            "`{raw}` is too large to tell which of its lines you have seen, so it was not \
             overwritten. Edit only your part, or send this same call again to overwrite it."
        )
    } else if read {
        let quote = host.decide_quietly("read_file", Some(raw)) == Outcome::Allow;
        replaces_unseen(raw, &path, &now, difference, lines, quote, history)
    } else {
        format!(
            "`{raw}` already exists ({lines} lines) and has not been read in this session. Read \
             it first, or send this same call again to overwrite it."
        )
    };
    let refusal = Ok(ToolOutput::failure(text));
    learn_secrets(call, host, &refusal);
    refusal.ok().map(|output| redact_output(output, host))
}

/// Takes a file as it is now into what the model knows, with what a command printed.
fn catch_up(history: &mut History, path: &Utf8Path, now: &Sight) {
    if history.views.digest(path) != Some(now.digest)
        || history.views.difference(path) != Some(Difference::default())
    {
        history.views.follow(path, now, false);
        // `cat` in a command shows a file as well as `read_file` does.
        if now.bytes.len() as u64 <= SHOWN_BY_A_COMMAND
            && std::str::from_utf8(&now.bytes)
                .is_ok_and(|text| history.has_shown(text, path.file_name().unwrap_or("")))
        {
            history.views.show(path, None);
        }
    }
}

/// What the model is told of a file that is not as it last saw it, or of which it saw
/// a part: the lines it has not seen, where they are few, and are then known to it.
fn replaces_unseen(
    raw: &str,
    path: &Utf8Path,
    now: &Sight,
    difference: Difference,
    lines: usize,
    quote: bool,
    history: &mut History,
) -> String {
    let unseen = history.views.unseen(path);
    let mut text = if difference.changed {
        format!("`{raw}` changed on disk after you last saw it, so it was not overwritten.")
    } else {
        format!(
            "You have seen {} of the {lines} lines of `{raw}`, so it was not overwritten.",
            lines.saturating_sub(unseen.len())
        )
    };
    let mut quoted = String::new();
    let whole = std::str::from_utf8(&now.bytes).ok().filter(|_| quote);
    if let Some(whole) = whole.filter(|_| unseen.len() <= QUOTED_LINES) {
        let mut wanted = unseen.iter().peekable();
        for (line, number) in whole.lines().zip(1_usize..) {
            if wanted.next_if_eq(&&number).is_some() {
                let _ = write!(quoted, "\n{number:>6}\t{line}");
            }
        }
    }
    let told = unseen.is_empty() || !quoted.is_empty() && quoted.len() <= QUOTED_BYTES;
    if unseen.is_empty() {
        if difference.moved {
            text.push_str(" Its lines are in another order now: read it again.");
        }
    } else if told {
        let _ = writeln!(text, " These lines are new to you:{quoted}");
    } else {
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        for line in unseen {
            match ranges.last_mut() {
                Some((_, end)) if end.saturating_add(1) == line => *end = line,
                _ => ranges.push((line, line)),
            }
        }
        let more = if ranges.len() > 8 { " and more" } else { "" };
        let ranges: Vec<String> = ranges
            .iter()
            .take(8)
            .map(|(start, end)| format!("{start}-{end}"))
            .collect();
        let _ = write!(text, " Read lines {}{more} first.", ranges.join(", "));
    }
    if !text.ends_with('\n') {
        text.push(' ');
    }
    if difference.gone > 0 {
        let _ = write!(text, "Lines you had seen are gone: {}. ", difference.gone);
    }
    text.push_str(
        "Then write the file with what it holds now, or edit only your part. Sending this same \
         call again overwrites it.",
    );
    if told {
        history.views.show(path, None);
    }
    text
}

/// Answer for a call refused because it already failed the same way.
fn repeated_failure_refusal(failures: usize) -> String {
    format!(
        "{REFUSAL_PREFIX} {failures} times in a row. Do not send it again. Read the error above \
         and change something: different arguments, another tool, or say what is blocking you."
    )
}

/// How every repeated-failure refusal begins.
const REFUSAL_PREFIX: &str = "not run: this exact call has failed";

/// Answer for the call that stalls the run.
const STALLED_CALL: &str =
    "not run: the run stopped because this call was sent again after two refusals";

/// Answer for the calls after a stall in the same batch.
const STOPPED_CALL: &str = "not run: the run stopped";

/// What the failure guard decided for one call.
enum Guard {
    /// The call runs.
    Run,
    /// The call is answered with a nudge and the turn goes on.
    Refuse(CallResult),
    /// The call is answered and the run stops, for the reason given.
    Stall(CallResult, String),
}

/// Checks failures in request order, across batches but only within this turn.
///
/// Looks at the trailing run of earlier results identical to `call` that all
/// failed. A call that already failed enough times is refused with a nudge;
/// one sent again after two refusals stalls the run.
fn failure_guard(
    call: &PreparedCall,
    host: &dyn Host,
    previous: &[CallResult],
    results: &[CallResult],
    limit: Option<u64>,
    cancelled: bool,
) -> Guard {
    // Cancellation retains its existing outcome and answers pending calls.
    if cancelled || host.cancellation().is_cancelled() {
        return Guard::Run;
    }
    let Some(limit) = limit else {
        return Guard::Run;
    };
    // A malformed, unoffered or denied call never runs but still failed, so
    // the run counts every failed answer. Once it holds `limit` of them, each
    // further identical call is answered here instead of running, so the
    // entries past the limit are this guard's own refusals. Counting them
    // this way does not depend on their text, which a result budget may cut.
    let limit = usize::try_from(limit).unwrap_or(usize::MAX).max(1);
    let run = previous
        .iter()
        .chain(results)
        .rev()
        .take_while(|result| result.output.is_error && identical_call(&result.call, call))
        .count();
    let failures = run.min(limit);
    let refusals = run.saturating_sub(limit);
    let deny = |text: String| {
        host.emit(Event::ToolDenied {
            call: call.clone(),
            reason: text.clone(),
        });
        CallResult {
            call: call.clone(),
            output: ToolOutput::failure(text),
            executed: false,
        }
    };
    if refusals >= 2 {
        return Guard::Stall(
            deny(STALLED_CALL.to_owned()),
            format!(
                "the model sent the failing `{}` call again after it was refused twice",
                call.name
            ),
        );
    }
    // The limit is how many identical failures in a row are allowed; the
    // next attempt is refused.
    if failures >= limit {
        return Guard::Refuse(deny(repeated_failure_refusal(failures)));
    }
    Guard::Run
}

/// Turns a guard decision into the answer given in place of running the call,
/// recording the call when it stalled the run.
fn guard_result(
    guard: Guard,
    call: &PreparedCall,
    stalled: &mut Option<(PreparedCall, String)>,
) -> Option<CallResult> {
    match guard {
        Guard::Run => None,
        Guard::Refuse(result) => Some(result),
        Guard::Stall(result, message) => {
            *stalled = Some((call.clone(), message));
            Some(result)
        }
    }
}

/// Executed calls the loop guard looks back over.
const LOOP_WINDOW: usize = 10;
/// Identical results in the window after which the same call is refused.
const LOOP_REPEATS: usize = 4;
/// Answer given in place of a call that keeps returning the same result.
const LOOP_REFUSAL: &str = "not run: this exact call has returned the same result {n} times. \
Do not send it again. Read the result above and change something: different arguments, \
another tool, or say what is blocking you.";
/// How every loop refusal begins.
const LOOP_REFUSAL_PREFIX: &str = "not run: this exact call has returned the same result";

/// Refuses a call that keeps returning the same result with nothing changed
/// in between, within this turn.
///
/// Only executed calls since the last change count, at most [`LOOP_WINDOW`]
/// of them. When the newest [`LOOP_REPEATS`] identical calls among them
/// succeeded with the same text, the call is refused; one sent again after
/// two such refusals stalls the run. Repeated failures are left to the
/// failure guard and its configurable cap. Arguments compare as JSON values, so key
/// order and spacing do not matter.
fn loop_guard(
    call: &PreparedCall,
    host: &dyn Host,
    previous: &[CallResult],
    results: &[CallResult],
    cancelled: bool,
) -> Guard {
    if cancelled || host.cancellation().is_cancelled() || call.name == "read_tool_result" {
        return Guard::Run;
    }
    let canonical = serde_json::from_str::<serde_json::Value>(&call.arguments).ok();
    let interact = call.name == "shell"
        && canonical
            .as_ref()
            .and_then(|value| value.get("action"))
            .and_then(serde_json::Value::as_str)
            == Some("interact");
    if interact {
        return Guard::Run;
    }
    let same = |other: &PreparedCall| {
        other.name == call.name
            && match (
                &canonical,
                serde_json::from_str::<serde_json::Value>(&other.arguments).ok(),
            ) {
                (Some(left), Some(right)) => *left == right,
                _ => other.arguments == call.arguments,
            }
    };
    let mut executed: usize = 0;
    let mut outputs: Vec<&ToolOutput> = Vec::new();
    let mut refusals: usize = 0;
    for result in previous
        .iter()
        .chain(results)
        .rev()
        .take_while(|result| !verify::is_change(result))
    {
        if result.executed {
            executed = executed.saturating_add(1);
            if executed > LOOP_WINDOW {
                break;
            }
            if same(&result.call) {
                outputs.push(&result.output);
            }
        } else if same(&result.call) && result.output.text.starts_with(LOOP_REFUSAL_PREFIX) {
            refusals = refusals.saturating_add(1);
        }
    }
    let looping = outputs.len() >= LOOP_REPEATS
        && outputs[..LOOP_REPEATS]
            .iter()
            .all(|output| !output.is_error && output.text == outputs[0].text);
    if !looping {
        return Guard::Run;
    }
    let deny = |text: String| {
        host.emit(Event::ToolDenied {
            call: call.clone(),
            reason: text.clone(),
        });
        CallResult {
            call: call.clone(),
            output: ToolOutput::failure(text),
            executed: false,
        }
    };
    if refusals >= 2 {
        return Guard::Stall(
            deny(STALLED_CALL.to_owned()),
            format!(
                "`{}` returned the same result {LOOP_REPEATS} times and was sent again after 2 \
                 refusals",
                call.name
            ),
        );
    }
    Guard::Refuse(deny(LOOP_REFUSAL.replace("{n}", &LOOP_REPEATS.to_string())))
}

/// The call as the guards compare it: in its repaired form when repair
/// changes it, the form earlier results are recorded in, so a repeated
/// near-miss is recognised as the call it runs as.
fn guard_view<'a>(
    call: &'a PreparedCall,
    offered: &[ToolSpec],
) -> std::borrow::Cow<'a, PreparedCall> {
    match repair::resolve(&call.name, &call.arguments, offered) {
        Ok(resolved) if repair::note(&resolved).is_some() => {
            std::borrow::Cow::Owned(PreparedCall {
                id: call.id.clone(),
                name: resolved.name,
                arguments: resolved.arguments.to_string(),
            })
        }
        _ => std::borrow::Cow::Borrowed(call),
    }
}

/// Answers a call that comes after a stall in the same batch.
fn stopped_call(call: &PreparedCall, host: &dyn Host) -> CallResult {
    host.emit(Event::ToolDenied {
        call: call.clone(),
        reason: STOPPED_CALL.to_owned(),
    });
    CallResult {
        call: call.clone(),
        output: ToolOutput::failure(STOPPED_CALL),
        executed: false,
    }
}

/// Retains and charges answers in request order, regardless of execution order.
#[allow(clippy::too_many_arguments)]
fn retain_result(
    mut result: CallResult,
    host: &dyn Host,
    history: &mut History,
    retains: bool,
    result_bytes: &mut usize,
    turn_cap: usize,
    tool_cap: usize,
    results: &mut Vec<CallResult>,
) {
    // Taken now, before any later call in the batch can change the file.
    let mut read = None;
    if result.executed
        && !result.output.is_error
        && result.call.name == "read_file"
        && let Some(path) = file_read(host, &result.call.arguments)
        && let Some(now) = Sight::of(&path)
    {
        history.record_read(&result.call.id, now.digest);
        history.views.follow(&path, &now, false);
        read = Some(path);
    }
    if result.executed
        && result.call.name == "shell"
        && shell_run_command(&result.call.arguments)
            .is_some_and(|command| rune_policy::checks::is_repeatable_check(&command))
    {
        history.record_check_generation(&result.call.id, rune_tools::shell::background().1);
    }
    let cap = turn_cap.saturating_sub(*result_bytes).min(tool_cap);
    let mut text = std::mem::take(&mut result.output.text);
    // A shortened view keeps the complete text one read away.
    if let Some(full) = result.output.full_text.take().filter(|_| retains)
        && let Ok(preview) = history.result_store_mut().spill(
            &result.call.name,
            &result.call.id,
            full,
            result.output.is_error,
            0,
        )
    {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        let _ = write!(
            text,
            "[full log: read_tool_result handle {}]",
            preview.handle
        );
    }
    let cut = text.len() > cap;
    let bounded = if text.len() > cap && retains {
        spill_result(history, &result, text, cap)
    } else if text.len() > cap {
        bound_result(text, cap)
    } else {
        text
    };
    if let Some(path) = read {
        let shown = views::shown_lines(&bounded, cut);
        history.views.show(&path, Some(&shown));
    }
    *result_bytes = result_bytes.saturating_add(bounded.len());
    result.output.text = bounded;
    results.push(result);
}

/// A call cleared to run, in the form it runs as.
struct Cleared {
    /// The effective call: the model's own unless it was repaired.
    call: PreparedCall,
    arguments: serde_json::Value,
    context: ExecutionContext,
    /// Appended to the result of a repaired call.
    note: Option<String>,
}

/// Resolves advertisement, arguments and authority on the turn thread.
///
/// The call is first resolved against the offered tools, which may repair
/// its name or arguments. Everything after that, from policy and hooks to
/// events, execution and the recorded result, sees the effective call.
fn prepare_call(
    call: &PreparedCall,
    host: &dyn Host,
    offered: &[ToolSpec],
    cancelled: &mut bool,
    tool_cap: usize,
    repaired: &mut Vec<(String, Resolved)>,
    rewritten: bool,
) -> std::result::Result<Cleared, CallResult> {
    if *cancelled || host.cancellation().is_cancelled() {
        *cancelled = true;
        return Err(CallResult {
            call: call.clone(),
            output: ToolOutput::failure(format!("not run: {} stopped the turn", host.stopped_by())),
            executed: false,
        });
    }

    let resolved = match repair::resolve(&call.name, &call.arguments, offered) {
        Ok(resolved) => resolved,
        Err(repair::Unresolved::UnknownTool) => {
            let names: Vec<&str> = offered.iter().map(|spec| spec.name.as_str()).collect();
            let reason = format!(
                "there is no tool named `{}`; the tools are {}",
                call.name,
                names.join(", ")
            );
            host.emit(Event::ToolDenied {
                call: call.clone(),
                reason: reason.clone(),
            });
            return Err(CallResult {
                call: call.clone(),
                output: ToolOutput::failure(reason),
                executed: false,
            });
        }
        Err(repair::Unresolved::InvalidJson(err)) => {
            // A malformed argument string is the model's error to correct.
            let output = ToolOutput::failure(format!(
                "the arguments for `{}` are not valid JSON: {err}",
                call.name
            ));
            return Err(CallResult {
                call: call.clone(),
                output,
                executed: false,
            });
        }
    };
    let note = repair::note(&resolved);
    // A shell command that is only an apply_patch heredoc runs as the patch
    // tool, whether or not that tool is offered. The recorded call stays as
    // the model sent it.
    if let Some(patch) = heredoc_patch(&resolved) {
        let arguments = serde_json::json!({ "input": patch });
        let effective = PreparedCall {
            id: call.id.clone(),
            name: "apply_patch".to_owned(),
            arguments: arguments.to_string(),
        };
        repaired.push((
            call.id.clone(),
            Resolved {
                name: effective.name.clone(),
                arguments: arguments.clone(),
                renamed_from: Some(call.name.clone()),
                repairs: Vec::new(),
                intercepted: true,
            },
        ));
        let note = Some(match note {
            Some(repair) => format!("{repair}\n{HEREDOC_NOTE}"),
            None => HEREDOC_NOTE.to_owned(),
        });
        return match authorize(&effective, arguments, host, cancelled, tool_cap, rewritten) {
            Ok(Authorized::Ready(arguments, context)) => Ok(Cleared {
                call: effective,
                arguments,
                context: *context,
                note,
            }),
            Ok(Authorized::Rewrite(call)) => {
                prepare_call(&call, host, offered, cancelled, tool_cap, repaired, true)
            }
            Err(result) => Err(with_note(result, note.as_deref())),
        };
    }
    // An unrepaired call keeps its argument text exactly as sent, which is
    // what the repeat and failure guards compare.
    let effective = if note.is_some() {
        host.emit(Event::CallRepaired {
            id: call.id.clone(),
            from: call.name.clone(),
            to: resolved.name.clone(),
            repairs: resolved.repairs.clone(),
        });
        repaired.push((call.id.clone(), resolved.clone()));
        PreparedCall {
            id: call.id.clone(),
            name: resolved.name,
            arguments: resolved.arguments.to_string(),
        }
    } else {
        call.clone()
    };
    match authorize(
        &effective,
        resolved.arguments,
        host,
        cancelled,
        tool_cap,
        rewritten,
    ) {
        Ok(Authorized::Ready(arguments, context)) => Ok(Cleared {
            call: effective,
            arguments,
            context: *context,
            note,
        }),
        Ok(Authorized::Rewrite(call)) => {
            prepare_call(&call, host, offered, cancelled, tool_cap, repaired, true)
        }
        Err(result) => Err(with_note(result, note.as_deref())),
    }
}

/// The last line of a shell heredoc that ran as the patch tool.
const HEREDOC_NOTE: &str = "[ran as the apply_patch tool]";

/// The patch of a `shell` run whose command is only an apply_patch heredoc.
fn heredoc_patch(resolved: &Resolved) -> Option<String> {
    if resolved.name != "shell"
        || resolved
            .arguments
            .get("action")
            .and_then(serde_json::Value::as_str)
            != Some("run")
    {
        return None;
    }
    let command = resolved.arguments.get("command")?.as_str()?;
    rune_tools::apply_patch::intercept(command).map(|(_, patch)| patch)
}

/// Appends a repaired call's note to the end of its result text.
/// The result for a call that needed an approval nothing in the session could give.
///
/// When a line ran several commands it names the one that held the call: the
/// one only a person may approve, with the reason, else the one no rule covers.
/// It also says what to do instead,
/// including not editing project files, such as a test script, to get a
/// command past the rules.
fn unapproved_text(tool: &str, action: &str, reason: &str) -> String {
    let held = reason
        .split_once(rune_policy::review::NEEDS_A_PERSON)
        .and_then(|(part, _)| part.strip_prefix('`')?.strip_suffix('`'))
        .map(|part| ("that needs a person's approval", part));
    let uncovered = || {
        reason
            .split_once("no rule matched `")
            .and_then(|(_, rest)| rest.split_once('`'))
            .map(|(part, _)| ("no rule covers", part))
    };
    let part = held
        .or_else(uncovered)
        .filter(|(_, part)| *part != action.trim())
        .map_or_else(String::new, |(why, part)| {
            format!(" (the part {why} is `{part}`)")
        });
    let why = reason
        .split_once(rune_policy::review::NEEDS_A_PERSON)
        .and_then(|(_, rest)| rest.strip_prefix(": "))
        .map_or_else(String::new, |why| format!(" The reason: {why}."));
    format!(
        "`{tool}` was not run: no rule allows `{action}`{part}, and this session has no way \
         to ask for approval.{why} Do not send it again in another form. Continue with the tools \
         and commands this session allows, or tell the user what to run or which rule to add. \
         Do not change project files to get a command through."
    )
}

fn with_note(mut result: CallResult, note: Option<&str>) -> CallResult {
    if let Some(note) = note {
        let text = &mut result.output.text;
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(note);
    }
    result
}

/// What `authorize` cleared a call for.
enum Authorized {
    /// The call may run with these arguments and context.
    Ready(serde_json::Value, Box<ExecutionContext>),
    /// A hook replaced the arguments; the new call is prepared again.
    Rewrite(PreparedCall),
}

/// Resolves policy, hooks and the execution context for an effective call.
///
/// A call that a hook already rewrote skips the hooks.
fn authorize(
    call: &PreparedCall,
    arguments: serde_json::Value,
    host: &dyn Host,
    cancelled: &mut bool,
    tool_cap: usize,
    rewritten: bool,
) -> std::result::Result<Authorized, CallResult> {
    let activity = host
        .tool_activity(&call.name)
        .unwrap_or_else(|| infer_activity(&call.name));

    // A command or an outside tool would take a mark for the value, or write the
    // mark where the value was.
    if matches!(Writes::of(call, host), Writes::Anything)
        && let Some(mark) = secrets::mark_in(&arguments)
    {
        let output = ToolOutput::from_error(&secrets::refusal(&mark));
        host.emit(Event::ToolDenied {
            call: call.clone(),
            reason: output.text.clone(),
        });
        return Err(CallResult {
            call: call.clone(),
            output,
            executed: false,
        });
    }

    let target = host.tool_permission_target(&call.name, &arguments);
    // A patch is decided path by path, each as the edit or write it makes.
    // One that does not parse runs, so the tool reports the parse error.
    let patch = if call.name == "apply_patch" {
        arguments
            .get("input")
            .and_then(serde_json::Value::as_str)
            .and_then(|input| rune_tools::apply_patch::parse(input).ok())
    } else {
        None
    };
    host.deciding(call);
    let (outcome, reason) = if let Some(patch) = &patch {
        for (name, path, arguments) in patch_decisions(patch) {
            let (outcome, reason) = host.decide_with_arguments(name, Some(path), &arguments);
            if outcome != Outcome::Allow {
                host.emit(Event::ToolDenied {
                    call: call.clone(),
                    reason: reason.clone(),
                });
                return Err(CallResult {
                    call: call.clone(),
                    output: ToolOutput::failure(format!(
                        "patch path `{path}` was not approved: {reason}"
                    )),
                    executed: false,
                });
            }
        }
        (Outcome::Allow, String::new())
    } else if call.name == "apply_patch" {
        (Outcome::Allow, String::new())
    } else {
        let directory = arguments.get("cwd").and_then(serde_json::Value::as_str);
        let _starting = rune_policy::git_use::Starting::in_directory(
            directory.filter(|_| call.name == "shell"),
        );
        host.decide_with_arguments(&call.name, target.as_deref(), &arguments)
    };

    match outcome {
        Outcome::Deny => {
            host.emit(Event::ToolDenied {
                call: call.clone(),
                reason: reason.clone(),
            });
            return Err(CallResult {
                call: call.clone(),
                output: ToolOutput::failure(format!(
                    "`{}` was refused by policy: {reason}",
                    call.name
                )),
                executed: false,
            });
        }
        Outcome::Ask => {
            // The host resolves an ask before reaching this point, so an
            // ask that arrives here means nothing could approve the call.
            // It is reported like a refusal, so the person watching sees
            // it, and the model is told why and not to retry, because the
            // same call will be held the same way every time.
            let action = target.as_deref().unwrap_or(&call.name);
            host.emit(Event::ToolDenied {
                call: call.clone(),
                reason: format!("{reason}; nothing in this session could approve it"),
            });
            return Err(CallResult {
                call: call.clone(),
                output: ToolOutput::failure(unapproved_text(&call.name, action, &reason)),
                executed: false,
            });
        }
        Outcome::Allow => {}
    }

    // Every image in a vision batch needs its own decision before the backend
    // sees any of them. A grant for the first path cannot cover the rest.
    if call.name == "vision"
        && let Some(paths) = arguments.get("paths").and_then(serde_json::Value::as_array)
    {
        for path in paths.iter().skip(1).filter_map(serde_json::Value::as_str) {
            let path = path.trim();
            let (outcome, reason) = host.decide_with_arguments(&call.name, Some(path), &arguments);
            if outcome != Outcome::Allow {
                host.emit(Event::ToolDenied {
                    call: call.clone(),
                    reason: reason.clone(),
                });
                return Err(CallResult {
                    call: call.clone(),
                    output: ToolOutput::failure(format!(
                        "vision image `{path}` was not approved: {reason}"
                    )),
                    executed: false,
                });
            }
        }
    }

    // A rename changes both names. Neither path's grant may authorize the
    // other, so resolve the destination through the same host policy as the source.
    if call.name == "rename_file"
        && let Some(destination) = arguments
            .get("new_path")
            .and_then(serde_json::Value::as_str)
    {
        let (outcome, reason) =
            host.decide_with_arguments(&call.name, Some(destination), &arguments);
        if outcome != Outcome::Allow {
            host.emit(Event::ToolDenied {
                call: call.clone(),
                reason: reason.clone(),
            });
            return Err(CallResult {
                call: call.clone(),
                output: ToolOutput::failure(format!(
                    "rename destination `{destination}` was not approved: {reason}"
                )),
                executed: false,
            });
        }
    }

    let private_access = call.name == "web_fetch"
        && arguments
            .get("allow_private")
            .and_then(serde_json::Value::as_bool)
            == Some(true);
    if private_access {
        let (outcome, reason) = host.decide_private_network(target.as_deref());
        if outcome != Outcome::Allow {
            host.emit(Event::ToolDenied {
                call: call.clone(),
                reason: reason.clone(),
            });
            return Err(CallResult {
                call: call.clone(),
                output: ToolOutput::failure(format!(
                    "private-network access was not approved: {reason}"
                )),
                executed: false,
            });
        }
    }
    let outside_sandbox = call.name == "shell"
        && arguments
            .get(rune_tools::shell::OUTSIDE_SANDBOX)
            .and_then(serde_json::Value::as_bool)
            == Some(true);
    if outside_sandbox {
        let (outcome, reason) = host.decide_outside_sandbox(target.as_deref(), &arguments);
        if outcome != Outcome::Allow {
            host.emit(Event::ToolDenied {
                call: call.clone(),
                reason: reason.clone(),
            });
            return Err(CallResult {
                call: call.clone(),
                output: ToolOutput::failure(format!(
                    "running outside the sandbox was not approved: {reason}"
                )),
                executed: false,
            });
        }
    }
    let outcome = if rewritten {
        Ok(PreToolOutcome::Allow)
    } else {
        host.pre_tool_outcome(call)
    };
    let veto = match outcome {
        Ok(PreToolOutcome::Allow) => None,
        Ok(PreToolOutcome::Veto(veto)) => Some(format!(
            "pre-tool hook `{}` vetoed: {}",
            veto.name, veto.reason
        )),
        Ok(PreToolOutcome::Rewrite { hook, arguments }) => {
            let call = PreparedCall {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments,
            };
            host.emit(Event::ToolRewritten {
                call: call.clone(),
                hook,
            });
            return Ok(Authorized::Rewrite(call));
        }
        Err(error) if error.code() == ErrorCode::Cancelled => {
            *cancelled = true;
            return Err(CallResult {
                call: call.clone(),
                output: ToolOutput::failure(format!(
                    "not run: {} stopped the turn",
                    host.stopped_by()
                )),
                executed: false,
            });
        }
        Err(error) => Some(format!("pre-tool hook failed: {error}")),
    };
    if let Some(reason) = veto {
        host.emit(Event::ToolDenied {
            call: call.clone(),
            reason: reason.clone(),
        });
        return Err(CallResult {
            call: call.clone(),
            output: ToolOutput::failure(reason),
            executed: false,
        });
    }
    // A hook may have observed cancellation while deciding to allow the call.
    if host.cancellation().is_cancelled() {
        *cancelled = true;
        return Err(CallResult {
            call: call.clone(),
            output: ToolOutput::failure(format!("not run: {} stopped the turn", host.stopped_by())),
            executed: false,
        });
    }
    let mut context = host
        .context()
        .with_private_network_access(private_access)
        .with_outside_sandbox(outside_sandbox);
    // Tools cut their own output to the result cap, so what they keep is what
    // the model is shown.
    let output_cap = context.max_output_bytes.min(tool_cap);
    context = context.with_output_cap(output_cap);
    if call.name == "edit_file" {
        // A missed edit may quote the file's closest lines, which is only
        // fair when reading the file would not need an approval.
        let read_target = host.tool_permission_target("read_file", &arguments);
        context = context.with_quote_files(
            host.decide_quietly("read_file", read_target.as_deref()) == Outcome::Allow,
        );
    }
    if let Some(patch) = &patch {
        context =
            context.with_quote_files(patch_decisions(patch).iter().all(|(_, path, _)| {
                host.decide_quietly("read_file", Some(path)) == Outcome::Allow
            }));
    }
    if call.name == "read_file" || call.name.starts_with("mcp_") {
        context = context.with_accepts_images(host.accepts_images());
    }

    host.emit(Event::ToolStarted {
        call: call.clone(),
        activity,
    });
    Ok(Authorized::Ready(arguments, Box::new(context)))
}

/// Every path a patch touches with the tool it is decided as, in patch order:
/// sources it changes or deletes as `edit_file`, files it creates as `write_file`.
///
/// Each comes with the arguments of that edit or write, so whoever decides
/// sees what the patch does to the file and not only where it is.
fn patch_decisions(
    patch: &rune_tools::apply_patch::Patch,
) -> Vec<(&'static str, &str, serde_json::Value)> {
    use rune_tools::apply_patch::Section;
    let mut decisions = Vec::new();
    for section in &patch.sections {
        match section {
            Section::Add { path, contents } => decisions.push((
                "write_file",
                path.as_str(),
                serde_json::json!({ "path": path, "content": contents }),
            )),
            Section::Delete { path } => decisions.push((
                "edit_file",
                path.as_str(),
                serde_json::json!({ "path": path, "delete": true }),
            )),
            Section::Update {
                path,
                move_to,
                chunks,
            } => {
                let edits: Vec<serde_json::Value> = chunks
                    .iter()
                    .map(|chunk| {
                        serde_json::json!({
                            "old_string": chunk.old_lines().join("\n"),
                            "new_string": chunk.new_lines().join("\n"),
                        })
                    })
                    .collect();
                decisions.push((
                    "edit_file",
                    path.as_str(),
                    serde_json::json!({ "path": path, "edits": edits }),
                ));
                if let Some(dest) = move_to {
                    decisions.push((
                        "write_file",
                        dest.as_str(),
                        serde_json::json!({ "path": dest, "moved_from": path, "edits": edits }),
                    ));
                }
            }
        }
    }
    decisions
}

/// Executes one offered, policy-approved call and preserves batch cancellation.
#[allow(clippy::too_many_arguments)]
fn execute_call(
    call: &PreparedCall,
    host: &dyn Host,
    offered: &[ToolSpec],
    cancelled: &mut bool,
    history: &mut History,
    output_cap: usize,
    tool_cap: usize,
    repaired: &mut Vec<(String, Resolved)>,
    watcher: &mut Watcher,
) -> CallResult {
    let Cleared {
        call,
        arguments,
        context,
        note,
    } = match prepare_call(call, host, offered, cancelled, tool_cap, repaired, false) {
        Ok(cleared) => cleared,
        Err(result) => return result,
    };
    // Somebody may have changed the file while the user was asked about this.
    let refused = overwrite_guard(&call, host, history);
    // Each changed path as written, resolved, and as it was before the call.
    let targets: Vec<(String, Utf8PathBuf, Option<Sight>)> = changed_paths(&call.name, &arguments)
        .into_iter()
        .map(|raw| {
            let path = resolved_path(host, &raw);
            let before = Sight::of(&path);
            (raw, path, before)
        })
        .collect();
    let writes = Writes::of(&call, host);
    match writes {
        Writes::Nothing => {}
        Writes::Named => {
            for (raw, path, before) in targets.iter().filter(|_| refused.is_none()) {
                let Some(before) = before else {
                    continue;
                };
                if history.views.may_be_others(path, before) {
                    let command = watcher.by_command(path);
                    if command != Some(true) {
                        let mixed = command.is_some() || history.views.changed_now(path);
                        host.before_replacing(raw, path, mixed);
                    }
                }
            }
            watcher.settle();
        }
        Writes::Anything => {
            watcher.begin();
            history.views.note_others(|path| watcher.by_command(path));
        }
    }
    // Retained output is owned by the history rather than the host. Supply
    // that store only after advertisement and policy checks have passed.
    let started = Instant::now();
    let execution = if let Some(output) = refused {
        Ok(output)
    } else if call.name == "read_tool_result" {
        let cap = context.max_output_bytes.min(output_cap);
        rune_tools::ReadToolResult::default().call(
            &arguments,
            &context
                .with_output_cap(cap)
                .with_result_store(history.shared_result_store()),
        )
    } else {
        let context = context.with_live_plan(history.shared_live_plan());
        caught(&call.name, || {
            host.execute_with_context(&call.name, &arguments, &context)
        })
    };
    let execution = execution.map(|mut output| {
        if !output.is_error {
            note_changes(&call, host, history, &arguments, &targets, &mut output);
        }
        output
    });
    let elapsed = started.elapsed();
    match writes {
        Writes::Nothing => {}
        Writes::Named => {
            let paths: Vec<Utf8PathBuf> = verify::named_paths(&call)
                .iter()
                .map(|raw| resolved_path(host, raw))
                .collect();
            watcher.touched(&paths);
            if let Ok(output) = &execution {
                note_brought_back(watcher, host, output);
            }
        }
        Writes::Anything => {
            let command = shell_run_command(&call.arguments);
            let only_checks = command
                .as_deref()
                .is_some_and(rune_policy::checks::is_repeatable_check);
            watcher.end(&call.id, only_checks);
            if let Some(command) = command.filter(|_| !only_checks) {
                let root = host.changes_workspace();
                history.views.leave_named(&command, root.as_deref());
            }
        }
    }
    let result = finish_call(&call, host, execution, elapsed, cancelled);
    with_note(result, note.as_deref())
}

/// Runs a tool, turning a panic in it into a failed call.
///
/// One broken tool must not end the turn: the model is told and can go another
/// way. A build that aborts on a panic ends the process before this matters.
fn caught(name: &str, run: impl FnOnce() -> Result<ToolOutput>) -> Result<ToolOutput> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
        .unwrap_or_else(|payload| Err(panicked(name, payload.as_ref())))
}

/// The error a call that panicked fails with.
fn panicked(name: &str, payload: &(dyn std::any::Any + Send)) -> RuneError {
    let message = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or("no message");
    RuneError::new(
        ErrorCode::Internal,
        format!("the tool `{name}` stopped on an internal error: {message}"),
    )
    .with_hint("the call may have done part of its work; check before repeating it")
}

/// Which files a call can change, as far as its arguments tell.
#[derive(Clone, Copy)]
enum Writes {
    /// None: it reads, asks or fetches.
    Nothing,
    /// The ones it names, or that its result does.
    Named,
    /// Any, so they have to be compared.
    Anything,
}

impl Writes {
    fn of(call: &PreparedCall, host: &dyn Host) -> Self {
        if verify::names_paths(&call.name) {
            return Self::Named;
        }
        let activity = host
            .tool_activity(&call.name)
            .unwrap_or_else(|| infer_activity(&call.name));
        // A child says itself what it changed.
        if activity == Activity::Delegate {
            return Self::Named;
        }
        let reads = call.name == "shell"
            && shell_run_command(&call.arguments)
                .is_some_and(|command| rune_policy::checks::reads_only(&command));
        if activity == Activity::Execute && !reads {
            Self::Anything
        } else {
            Self::Nothing
        }
    }
}

/// Takes the files a child changed in the project as they are now, so the next
/// command is not taken to have changed them.
fn note_brought_back(watcher: &mut Watcher, host: &dyn Host, output: &ToolOutput) {
    if let Some(changes) = &output.changes {
        let paths: Vec<Utf8PathBuf> = changes
            .files
            .iter()
            .map(|raw| resolved_path(host, raw))
            .collect();
        watcher.touched(&paths);
    }
}

/// After a successful change, records what the model now knows of each path
/// and says when a file had changed on disk since it last saw it.
fn note_changes(
    call: &PreparedCall,
    host: &dyn Host,
    history: &mut History,
    arguments: &serde_json::Value,
    targets: &[(String, Utf8PathBuf, Option<Sight>)],
    output: &mut ToolOutput,
) {
    if call.name == "rename_file"
        && let (Some(source), Some(destination)) = (
            arguments.get("path").and_then(serde_json::Value::as_str),
            arguments
                .get("new_path")
                .and_then(serde_json::Value::as_str),
        )
    {
        let (source, destination) = (
            resolved_path(host, source),
            resolved_path(host, destination),
        );
        history.views.rename(&source, &destination);
        history.views.leave(&source, None);
        history
            .views
            .leave(&destination, Sight::of(&destination).as_ref());
    }
    let mut stale: Vec<&str> = Vec::new();
    for (raw, path, before) in targets {
        if let Some(before) = before {
            if history
                .views
                .digest(path)
                .is_some_and(|seen| seen != before.digest)
                && !stale.contains(&raw.as_str())
            {
                stale.push(raw);
            }
            // What somebody else changed is still unknown to the model afterwards.
            if call.name != "write_file" {
                catch_up(history, path, before);
            }
        }
        let after = Sight::of(path);
        if let Some(after) = &after {
            history.views.follow(path, after, true);
        }
        if call.name == "write_file" {
            history.views.show(path, None);
        }
        history.views.leave(path, after.as_ref());
    }
    let notice = match stale.as_slice() {
        [] => return,
        [_] => "[the file had changed on disk since you last read it]".to_owned(),
        several => format!(
            "[these files had changed on disk since you last read them: {}]",
            several.join(", ")
        ),
    };
    if !output.text.is_empty() && !output.text.ends_with('\n') {
        output.text.push('\n');
    }
    output.text.push_str(&notice);
}

/// What the model is told of a call that was stopped: by whom, and what it had
/// printed by then, which a tool passes on as the error's observed value.
fn stopped_output(by: &str, printed: Option<&str>) -> ToolOutput {
    ToolOutput::failure(
        match printed.map(str::trim_end).filter(|text| !text.is_empty()) {
            Some(printed) => format!(
                "{by} stopped this call before it finished. Its output until then:\n{printed}"
            ),
            None => format!("{by} stopped this call before it finished"),
        },
    )
}

/// Reports execution and preserves a cancellation for calls still pending.
/// Replaces the credentials of this process and the project's secrets in what a
/// tool returned, once, before anything else sees it.
fn redact_output(mut output: ToolOutput, host: &dyn Host) -> ToolOutput {
    let credentials = host.secrets();
    let redact = |text: &mut String| {
        if let std::borrow::Cow::Owned(clean) =
            rune_net::redact::redact_credentials(text, &credentials)
        {
            *text = clean;
        }
        if let std::borrow::Cow::Owned(clean) = secrets::mask(text) {
            *text = clean;
        }
    };
    redact(&mut output.text);
    for text in [&mut output.full_text, &mut output.diff]
        .into_iter()
        .flatten()
    {
        redact(text);
    }
    output
}

/// Commands left running that read a `.env` file, by the session their later
/// output is asked for with.
static SHOWS_SETTINGS: std::sync::Mutex<SortedSet<String>> =
    std::sync::Mutex::new(SortedSet::new());

/// Learns the secrets of the files a call read, which its output may show in
/// part or without their names.
fn learn_secrets(call: &PreparedCall, host: &dyn Host, execution: &Result<ToolOutput>) {
    let shown = match execution {
        Ok(output) => output.full_text.as_deref().unwrap_or(&output.text),
        Err(error) => error.detail().observed.as_deref().unwrap_or_default(),
    };
    let paged = call.name == "read_file" && call.arguments.contains("start_line");
    let continued = call.arguments.contains("session_id");
    if !paged && !continued && !call.arguments.contains(".env") && !shown.contains(".env") {
        return;
    }
    let context = host.context();
    let arguments: serde_json::Value = serde_json::from_str(&call.arguments).unwrap_or_default();
    let text = |key: &str| arguments.get(key).and_then(serde_json::Value::as_str);
    let mut sessions = SHOWS_SETTINGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut shows = text("session_id").is_some_and(|id| sessions.contains(id));
    let directory = context.workspace().join(text("cwd").unwrap_or_default());
    for words in ["path", "command", "input", "chars"]
        .into_iter()
        .filter_map(text)
    {
        shows |= secrets::names_env_file(words);
        secrets::learn_named(&directory, words);
    }
    if shows && call.name == "shell" {
        let left = crate::ledger::session_mentions(shown);
        sessions.extend(left.into_iter().filter(|(_, runs)| *runs).map(|(id, _)| id));
    }
    drop(sessions);
    secrets::learn_named(context.workspace(), shown);
    if shows || secrets::names_env_file(shown) {
        secrets::learn_shown(shown);
    }
    if paged && let Some(path) = text("path") {
        secrets::learn_key_file(&resolved_path(host, path));
    }
}

fn finish_call(
    call: &PreparedCall,
    host: &dyn Host,
    execution: Result<ToolOutput>,
    elapsed: Duration,
    cancelled: &mut bool,
) -> CallResult {
    learn_secrets(call, host, &execution);
    let output = match execution {
        Ok(output) => redact_output(output, host),
        Err(err) if matches!(err.code(), ErrorCode::Cancelled) => {
            *cancelled = true;
            return CallResult {
                call: call.clone(),
                output: redact_output(
                    stopped_output(host.stopped_by(), err.detail().observed.as_deref()),
                    host,
                ),
                executed: false,
            };
        }
        // Preserve the diagnostic even when the host bypasses the registry.
        Err(err) => redact_output(ToolOutput::from_error(&err), host),
    };
    if !output.is_error
        && let Some(update) = &output.plan_update
    {
        host.emit(Event::PlanUpdated {
            update: update.clone(),
        });
    }
    host.emit(Event::ToolFinished {
        call: call.clone(),
        output: output.clone(),
        elapsed,
    });
    CallResult {
        call: call.clone(),
        output,
        executed: true,
    }
}

/// Returns the fallback activity for a host without registered metadata.
///
/// An unknown name is treated as an execution, which is the conservative
/// answer for presentation purposes.
pub(crate) fn infer_activity(name: &str) -> Activity {
    match name {
        "read_file" | "read_tool_result" | "git_diff" | "syntax_diagnostics" => Activity::Read,
        "glob_files" => Activity::List,
        "grep_files" => Activity::Search,
        "write_file" | "rename_file" | "create_directory" => Activity::Write,
        "edit_file" | "apply_patch" => Activity::Edit,
        "shell" => Activity::Execute,
        "web_fetch" | "web_search" => Activity::Network,
        "subagent" => Activity::Delegate,
        "ask_user_question" => Activity::Interact,
        "update_plan" => Activity::Plan,
        _ => Activity::Execute,
    }
}

/// Resolves built-in targets for hosts without a registry.
pub fn infer_target(name: &str, arguments: &serde_json::Value) -> Option<String> {
    static BUILTIN: std::sync::OnceLock<Option<Registry>> = std::sync::OnceLock::new();
    match BUILTIN.get_or_init(|| rune_tools::inventory::builtin_default().ok()) {
        Some(registry) => permission_target_for(registry, name, arguments),
        None => infer_target_standalone(name, arguments),
    }
}

/// Marker appended to a result cut by the turn's result budget.
const RESULT_TRUNCATION_MARKER: &str = "\n[tool result truncated at the turn's result limit]";

/// Stores the full body before reducing the model-visible text. Metadata is
/// charged to both result budgets, so a tiny or exhausted budget can still
/// answer the call with an empty body without exceeding its limit.
fn spill_result(history: &mut History, result: &CallResult, text: String, cap: usize) -> String {
    match history.result_store_mut().spill(
        &result.call.name,
        &result.call.id,
        text,
        result.output.is_error,
        cap,
    ) {
        Ok(preview) => {
            let marker = format!(
                "\n[{} bytes retained; handle {}]",
                preview.retained_bytes, preview.handle
            );
            if marker.len() > cap {
                return String::new();
            }
            let mut end = preview.text.len().min(cap.saturating_sub(marker.len()));
            while end > 0 && !preview.text.is_char_boundary(end) {
                end = end.saturating_sub(1);
            }
            let mut output = preview.text.get(..end).unwrap_or_default().to_owned();
            output.push_str(&marker);
            output
        }
        Err(err) => bound_result(format!("[tool result could not be retained: {err}]"), cap),
    }
}

/// Cuts a rendered tool result to the bytes the turn can still retain.
///
/// The retained length is charged against the turn's budget, marker included, so
/// the bytes the turn accumulates across its steps can never exceed the limit. A
/// result is therefore whole, or carries the full marker, or is empty: a
/// fragment with no room for the marker would look like the whole result. An
/// empty body still records the answer a call must have, because an unanswered
/// call is an invalid request.
fn bound_result(content: String, remaining: usize) -> String {
    if content.len() <= remaining {
        return content;
    }
    if remaining <= RESULT_TRUNCATION_MARKER.len() {
        return String::new();
    }
    let mut end = remaining.saturating_sub(RESULT_TRUNCATION_MARKER.len());
    while end > 0 && !content.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    let mut out = content.get(..end).unwrap_or_default().to_owned();
    out.push_str(RESULT_TRUNCATION_MARKER);
    out
}

/// Merges adjacent text parts into one, so a delta-per-character stream does not
/// produce one transcript entry per character.
/// Builds an assistant turn's parts from a response, in the order its events
/// arrived with adjacent text merged, and the calls it asked for.
///
/// Reasoning is kept, so a provider that requires its own reasoning replayed
/// is never sent a conversation with the thinking removed.
#[must_use]
fn assistant_parts(outcome: &StreamOutcome) -> (Vec<ContentPart>, Vec<PreparedCall>) {
    let tool_calls = outcome.tool_calls();
    let mut parts: Vec<ContentPart> = Vec::new();
    let mut pending_calls = Vec::new();
    for event in &outcome.events {
        match event {
            rune_net::stream::ProviderEvent::TextDelta { delta } => {
                parts.push(ContentPart::Text {
                    text: delta.clone(),
                });
            }
            rune_net::stream::ProviderEvent::ReasoningDelta { delta } => {
                parts.push(ContentPart::Reasoning {
                    text: delta.clone(),
                });
            }
            rune_net::stream::ProviderEvent::ToolCallEnd { id, arguments } => {
                let name = tool_calls
                    .iter()
                    .find(|(call_id, _, _)| call_id == &id.to_string())
                    .map(|(_, name, _)| name.clone())
                    .unwrap_or_default();
                parts.push(ContentPart::ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: arguments.clone(),
                });
                pending_calls.push(PreparedCall {
                    id: id.to_string(),
                    name,
                    arguments: arguments.clone(),
                });
            }
            _ => {}
        }
    }
    (coalesce_text(parts), pending_calls)
}

/// Builds the assistant turn of a response, as the conversation and every saved
/// session hold it, and the calls it asked for.
///
/// What the provider wants back travels with who wrote it: without that a
/// conversation read from its log would send it to any other provider.
#[must_use]
pub fn answer_turn(outcome: &StreamOutcome) -> (Turn, Vec<PreparedCall>) {
    let (parts, calls) = assistant_parts(outcome);
    let mut answer = Turn::assistant(0, parts);
    answer.replay.clone_from(&outcome.replay);
    answer.origin.clone_from(&outcome.origin);
    (answer, calls)
}

/// The placeholder assistant turn for a reply cut off before any answer.
const NO_REPLY: &str = "[no reply: the output limit was reached]";

/// Converts a history length to a journal position.
fn position(len: usize) -> u64 {
    u64::try_from(len).unwrap_or(u64::MAX)
}

/// Adds a harness note as [`History::push_harness_note`] does and journals it.
fn push_note(history: &mut History, host: &dyn Host, kind: &'static str, text: &str) {
    host.note_added(kind);
    let len = position(history.len());
    let joins = history
        .last()
        .is_some_and(|turn| turn.role == rune_net::message::Role::User);
    history.push_harness_note(text);
    host.journal(&JournalEntry::Note {
        at: if joins { len.saturating_sub(1) } else { len },
        placement: if joins {
            NotePlacement::UserPart
        } else {
            NotePlacement::UserTurn
        },
        text: text.to_owned(),
    });
}

/// Adds a harness note as its own user turn, journals it at its position and
/// counts it under `kind`.
pub fn push_user_note(history: &mut History, host: &dyn Host, kind: &'static str, text: &str) {
    host.note_added(kind);
    host.journal(&JournalEntry::Note {
        at: position(history.len()),
        placement: NotePlacement::UserTurn,
        text: text.to_owned(),
    });
    history.push_user(text);
}

fn coalesce_text(parts: Vec<ContentPart>) -> Vec<ContentPart> {
    let mut out: Vec<ContentPart> = Vec::with_capacity(parts.len());
    for part in parts {
        match (out.last_mut(), &part) {
            (Some(ContentPart::Text { text }), ContentPart::Text { text: next }) => {
                text.push_str(next);
            }
            // Reasoning arrives one delta at a time like text, so it is merged
            // the same way rather than kept as a part per token.
            (Some(ContentPart::Reasoning { text }), ContentPart::Reasoning { text: next }) => {
                text.push_str(next);
            }
            _ => out.push(part),
        }
    }
    out
}

/// Drains steering and appends it to the history as a user turn.
fn apply_steering(
    history: &mut History,
    queue: &SteeringQueue,
    boundary: Boundary,
    host: &dyn Host,
) -> bool {
    let drained = queue.drain(boundary);
    if drained.is_empty() {
        return false;
    }
    let mut text = crate::steering::render_steering(&drained);
    secrets::mask_typed_in(&mut text);
    history.push_user(text.clone());
    host.emit(Event::SteeringApplied {
        boundary,
        count: drained.len(),
        text,
    });
    true
}

/// Returns the effective outcome for a call given the permission mode.
///
/// Full access asks nothing and holds to none of the shipped rules, but a
/// refusal someone wrote is what they want in every mode. The other modes leave
/// the rule evaluation alone, because the rules are the user's expression of
/// intent.
#[must_use]
pub fn effective_outcome(
    mode: PermissionMode,
    decision: &rune_policy::decision::Decision,
) -> Outcome {
    match mode {
        PermissionMode::FullAccess if !decision.is_written_refusal() => Outcome::Allow,
        _ => decision.outcome,
    }
}

/// Builds a registry lookup helper for a target pattern.
///
/// Present so the loop and the command surface agree on how a target is derived
/// from arguments; a divergence between them would mean a rule matching one path
/// in the loop and another outside it. Registered declarations, including no
/// target, are authoritative. Unregistered built-in names use argument fallback.
#[must_use]
pub fn permission_target_for(
    registry: &Registry,
    name: &str,
    arguments: &serde_json::Value,
) -> Option<String> {
    if registry.contains(name) {
        registry.permission_target(name, arguments)
    } else {
        infer_target_standalone(name, arguments)
    }
}

/// Returns the permission target without a host.
fn infer_target_standalone(name: &str, arguments: &serde_json::Value) -> Option<String> {
    match name {
        "read_file" | "write_file" | "edit_file" | "rename_file" | "create_directory"
        | "glob_files" | "grep_files" | "syntax_diagnostics" => arguments
            .get("path")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        "apply_patch" => arguments
            .get("input")
            .and_then(serde_json::Value::as_str)
            .and_then(|input| rune_tools::apply_patch::paths(input).into_iter().next()),
        "shell" => arguments
            .get("command")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        "web_fetch" => arguments
            .get("url")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        _ => None,
    }
}

/// Evaluates a rule set for a call, applying the mode.
#[must_use]
pub fn decide_call(
    rules: &RuleSet,
    mode: PermissionMode,
    name: &str,
    target: Option<&str>,
) -> (Outcome, String) {
    let fallback = rune_policy::decision::mode_default(mode);
    let target = target.unwrap_or("");
    let decision = rules.evaluate(name, target, fallback);
    let outcome = effective_outcome(mode, &decision);
    (outcome, decision.explain())
}

/// Evaluates a call using the workspace its file tools resolve paths against.
#[must_use]
pub fn decide_call_in_workspace(
    rules: &RuleSet,
    mode: PermissionMode,
    name: &str,
    target: Option<&str>,
    workspace: &Utf8Path,
) -> (Outcome, String) {
    let fallback = rune_policy::decision::mode_default(mode);
    // A command of a child runs in the child's copy and names files there. The
    // paths of its other calls are given as the project's.
    let copy = (name == "shell").then(|| crate::acting::workspace(workspace));
    let workspace = copy.as_deref().unwrap_or(workspace);
    let decision = rules.evaluate_in_workspace(name, target.unwrap_or(""), fallback, workspace);
    let outcome = effective_outcome(mode, &decision);
    (outcome, decision.explain())
}

/// Resolves private-network access for a fetch by the rules alone; what they
/// leave open is `Ask`, for the user to decide.
///
/// Only a rule naming this authority at a layer the user controls can grant it.
/// Broad web grants and project rules cannot.
#[must_use]
pub fn private_network_by_rules(rules: &RuleSet, target: Option<&str>) -> (Outcome, String) {
    let mut naming = RuleSet::new();
    for rule in rules.rules() {
        if rule.tool == "web_fetch_private"
            && (rule.outcome != Outcome::Allow || rule.layer >= rune_policy::decision::Layer::User)
        {
            naming.push(rule.clone());
        }
    }
    let target = target.unwrap_or("web_fetch_private");
    let decision = naming.evaluate("web_fetch_private", target, Outcome::Ask);
    let reason = format!(
        "private-network access for this fetch and its redirects; {}",
        decision.explain()
    );
    (decision.outcome, reason)
}

/// Signature of a message the loop appends when a step limit is reached.
#[must_use]
pub fn step_limit_notice(limit: u64) -> String {
    format!("The turn reached its limit of {limit} model steps before finishing.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_that_names_the_failure_is_not_told_of_it() {
        let record = verify::CheckRecord {
            index: 0,
            call_id: "c".to_owned(),
            command: "go test ./...".to_owned(),
            passed: false,
            filtered: false,
            exit_code: Some(1),
            failing: vec!["pkg/printer.TestWriterKeepsMode".to_owned()],
            signature: String::new(),
        };
        for answer in [
            "One test fails here: it needs another user.",
            "3 failures, the same without my change.",
            "TestWriterKeepsMode cannot run in this sandbox.",
            "Two tests failed before and after.",
        ] {
            assert!(owns_up(answer, &record), "{answer}");
        }
        for answer in [
            "Done, everything passes.",
            "All tests pass, 0 failed.",
            "It runs without failures and nothing fails.",
            "",
        ] {
            assert!(!owns_up(answer, &record), "{answer}");
        }
    }

    #[test]
    fn the_meter_line_reports_what_is_known_and_leaves_out_the_rest() {
        let full = Meter {
            step: 3,
            context: Some(12_345),
            usage: Usage {
                input_tokens: Some(40_100),
                output_tokens: Some(2_150),
                cache_read_tokens: Some(30_000),
                ..Usage::default()
            },
            cost: Some(12_345),
            elapsed: Duration::from_secs(84),
        };
        assert_eq!(
            meter_line(&full),
            "[run] step 3 | context 12.3k tokens | in 40.1k (cached 30.0k) out 2.1k | $0.01 | 1.4 min"
        );
        let bare = Meter {
            step: 1,
            context: None,
            usage: Usage::default(),
            cost: None,
            elapsed: Duration::from_secs(5),
        };
        assert_eq!(meter_line(&bare), "[run] step 1 | 0.0 min");
        assert_eq!(compact_count(999), "999");
        assert_eq!(compact_count(1_250_000), "1.2M");
    }

    #[test]
    fn an_unapproved_call_names_the_part_no_rule_covers() {
        let line = "npm test 2>&1 | tail -5; make deploy";
        let text = unapproved_text(
            "shell",
            line,
            "ask: no rule matched `make deploy`, so the mode's default applies",
        );
        assert!(
            text.starts_with(&format!("`shell` was not run: no rule allows `{line}`")),
            "{text}"
        );
        assert!(
            text.contains("(the part no rule covers is `make deploy`)"),
            "{text}"
        );
        assert!(
            text.contains("Do not change project files to get a command through."),
            "{text}"
        );
        // A single command is not named twice.
        let text = unapproved_text(
            "shell",
            "make deploy",
            "ask: no rule matched `make deploy`, so the mode's default applies",
        );
        assert!(!text.contains("the part no rule covers"), "{text}");
        // A command only a person may approve is what held the line, whatever
        // else in it no rule covers.
        let text = unapproved_text(
            "shell",
            "python gen.py && rm a.txt",
            "`rm a.txt` needs a person's approval: the program destroys data",
        );
        assert!(
            text.contains("(the part that needs a person's approval is `rm a.txt`)"),
            "{text}"
        );
        assert!(!text.contains("is `python gen.py`"), "{text}");
        // A reason in another form is left out rather than guessed at.
        let text = unapproved_text("web_fetch", "https://example.com", "ask: a rule asks");
        assert!(text.starts_with("`web_fetch` was not run"), "{text}");
        assert!(!text.contains("the part no rule covers"), "{text}");
    }

    fn verdict_of(reply: &str) -> JudgeVerdict {
        parse_judge_reply(reply).expect("a verdict")
    }

    #[test]
    fn a_judge_reply_is_read_from_the_outermost_braces() {
        let verdict = verdict_of(
            "Verdict:\n{\"status\":\"continue\",\"reason\":\" no check ran. \",\"next\":\"run it\",\"extra\":1} thanks",
        );
        assert_eq!(verdict.status, "continue");
        assert_eq!(verdict.reason, "no check ran.");
        assert_eq!(verdict.next, "run it");
    }

    #[test]
    fn an_unreadable_judge_reply_is_no_verdict() {
        for reply in [
            "",
            "no json",
            "} backwards {",
            "{not json}",
            "[1]",
            r#"{"reason":"no status"}"#,
            r#"{"status":"maybe","reason":"r"}"#,
            r#"{"status":1}"#,
        ] {
            assert_eq!(parse_judge_reply(reply), None, "{reply}");
        }
    }

    #[test]
    fn a_missing_or_null_next_is_empty() {
        let verdict = verdict_of(r#"{"status":"blocked","reason":"r","next":null}"#);
        assert_eq!(verdict.status, "blocked");
        assert_eq!(verdict.next, "");
        assert_eq!(verdict_of(r#"{"status":"done"}"#).reason, "");
    }

    #[test]
    fn a_judge_reason_and_next_are_cut_on_a_character_boundary() {
        let long = "é".repeat(400);
        let reply = serde_json::json!({"status": "continue", "reason": long, "next": long});
        let verdict = verdict_of(&reply.to_string());
        assert_eq!(verdict.reason.len(), 500);
        assert_eq!(verdict.next.len(), 500);
        assert!(verdict.reason.chars().all(|c| c == 'é'));
        assert_eq!(cut_bytes("aé", 2), "a");
        assert_eq!(cut_bytes("ab", 9), "ab");
    }

    #[test]
    fn judge_text_is_not_taken_for_a_placeholder() {
        assert_eq!(
            judge_continue_note("see {next}", "use {reason}"),
            "<harness_check>The objective is not met yet: see {next} Next: use {reason}</harness_check>"
        );
        let prompt = judge_prompt("reach {verdict} and {last_check}", &[], false);
        assert!(
            prompt.contains("Objective: reach {verdict} and {last_check}\n"),
            "{prompt}"
        );
        assert!(
            prompt.contains("Harness record: verification not_applicable.\n"),
            "{prompt}"
        );
    }

    #[test]
    fn an_empty_next_asks_the_model_to_decide() {
        assert_eq!(
            judge_continue_note("r.", ""),
            "<harness_check>The objective is not met yet: r. Next: decide the next step from the evidence above.</harness_check>"
        );
    }

    #[test]
    fn only_a_shell_run_has_a_command() {
        assert_eq!(
            shell_run_command(r#"{"action":"run","command":" cargo test "}"#).as_deref(),
            Some("cargo test")
        );
        assert_eq!(
            shell_run_command(r#"{"action":"read","session":"s1"}"#),
            None
        );
        assert_eq!(shell_run_command("not json"), None);
    }

    #[test]
    fn transcript_text_parts_are_coalesced() {
        let parts = vec![
            ContentPart::Text {
                text: "a".to_owned(),
            },
            ContentPart::Text {
                text: "b".to_owned(),
            },
            ContentPart::Reasoning {
                text: "thinking".to_owned(),
            },
            ContentPart::Text {
                text: "c".to_owned(),
            },
        ];
        let merged = coalesce_text(parts);
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].as_text(), Some("ab"));
        assert_eq!(merged[2].as_text(), Some("c"));
    }

    #[test]
    fn coalescing_leaves_a_single_part_alone() {
        let parts = vec![ContentPart::Text {
            text: "only".to_owned(),
        }];
        assert_eq!(coalesce_text(parts).len(), 1);
    }

    #[test]
    fn coalescing_an_empty_list_yields_an_empty_list() {
        assert!(coalesce_text(Vec::new()).is_empty());
    }

    #[test]
    fn a_result_inside_its_budget_is_kept_whole() {
        let bounded = bound_result("short".to_owned(), 64);
        assert_eq!(bounded, "short");
    }

    #[test]
    fn a_result_past_its_budget_is_cut_and_charged_in_full() {
        let content = "x".repeat(1024);
        let bounded = bound_result(content, 128);
        assert_eq!(bounded.len(), 128, "the marker was not charged");
        assert!(bounded.ends_with("result limit]"), "{bounded}");
    }

    #[test]
    fn an_exhausted_budget_leaves_no_payload_behind() {
        // Nothing is left to retain, but the call still needs an answer.
        assert!(bound_result("x".repeat(1024), 0).is_empty());
        // A fragment with no room for the marker would look like a whole
        // result, so the body is empty rather than misleading.
        assert!(bound_result("x".repeat(1024), 8).is_empty());
    }

    #[test]
    fn a_cut_result_never_splits_a_character() {
        let content = "\u{1f600}".repeat(64);
        let budget = RESULT_TRUNCATION_MARKER.len() + 6;
        let bounded = bound_result(content, budget);
        assert!(bounded.len() <= budget, "{}", bounded.len());
        assert!(bounded.ends_with(RESULT_TRUNCATION_MARKER), "{bounded}");
    }

    #[test]
    fn full_access_holds_to_a_written_refusal_and_to_nothing_else() {
        use rune_policy::decision::Layer;
        for (outcome, layer, expected) in [
            (Outcome::Deny, Layer::User, Outcome::Deny),
            (Outcome::Deny, Layer::Project, Outcome::Deny),
            (Outcome::Deny, Layer::Session, Outcome::Deny),
            (Outcome::Deny, Layer::Default, Outcome::Allow),
            (Outcome::Ask, Layer::User, Outcome::Allow),
            (Outcome::Ask, Layer::Default, Outcome::Allow),
        ] {
            let decision = rune_policy::decision::Decision::matched(outcome, layer, "rule");
            assert_eq!(
                effective_outcome(PermissionMode::FullAccess, &decision),
                expected,
                "{outcome} at the {layer} layer"
            );
            for mode in [PermissionMode::Ask, PermissionMode::Auto] {
                assert_eq!(effective_outcome(mode, &decision), outcome);
            }
        }
    }

    #[test]
    fn a_call_with_no_rules_falls_back_to_the_mode() {
        let rules = RuleSet::new();
        let (outcome, _) = decide_call(&rules, PermissionMode::Ask, "shell", Some("ls"));
        assert_eq!(outcome, Outcome::Ask);
        let (outcome, _) = decide_call(&rules, PermissionMode::FullAccess, "shell", Some("ls"));
        assert_eq!(outcome, Outcome::Allow);
    }

    #[test]
    fn a_rule_decides_the_call_and_explains_itself() {
        let mut rules = RuleSet::new();
        rules.push(rune_policy::rules::Rule::deny(
            "*",
            "git push*",
            rune_policy::decision::Layer::User,
        ));
        let (outcome, reason) = decide_call(
            &rules,
            PermissionMode::Ask,
            "shell",
            Some("git push origin"),
        );
        assert_eq!(outcome, Outcome::Deny);
        assert!(reason.contains("git push"), "{reason}");
    }

    #[test]
    fn a_written_deny_holds_in_full_access_for_the_calls_it_names() {
        let mut rules = RuleSet::new();
        rules.push(rune_policy::rules::Rule::deny(
            "*",
            "git push*",
            rune_policy::decision::Layer::User,
        ));
        for (command, expected) in [
            ("git push origin", Outcome::Deny),
            ("cd work && git push", Outcome::Deny),
            ("git status", Outcome::Allow),
        ] {
            let (outcome, reason) =
                decide_call(&rules, PermissionMode::FullAccess, "shell", Some(command));
            assert_eq!(outcome, expected, "{command}: {reason}");
        }
    }

    #[test]
    fn activity_is_inferred_for_each_builtin_name() {
        assert_eq!(infer_activity("read_file"), Activity::Read);
        assert_eq!(infer_activity("git_diff"), Activity::Read);
        assert_eq!(infer_activity("syntax_diagnostics"), Activity::Read);
        assert_eq!(infer_activity("glob_files"), Activity::List);
        assert_eq!(infer_activity("grep_files"), Activity::Search);
        assert_eq!(infer_activity("write_file"), Activity::Write);
        assert_eq!(infer_activity("edit_file"), Activity::Edit);
        assert_eq!(infer_activity("shell"), Activity::Execute);
        assert_eq!(infer_activity("web_fetch"), Activity::Network);
        assert_eq!(infer_activity("ask_user_question"), Activity::Interact);
    }

    #[test]
    fn an_unknown_tool_name_is_treated_as_an_execution() {
        assert_eq!(infer_activity("something_new"), Activity::Execute);
    }

    #[test]
    fn the_permission_target_is_read_from_the_documented_argument() {
        let arguments = serde_json::json!({ "path": "src/main.rs" });
        assert_eq!(
            infer_target_standalone("read_file", &arguments).as_deref(),
            Some("src/main.rs")
        );
        assert_eq!(
            infer_target_standalone("edit_file", &arguments).as_deref(),
            Some("src/main.rs")
        );
        assert_eq!(
            infer_target_standalone("syntax_diagnostics", &arguments).as_deref(),
            Some("src/main.rs")
        );
    }

    #[test]
    fn the_shell_target_is_the_command() {
        let arguments = serde_json::json!({ "command": "git status" });
        assert_eq!(
            infer_target_standalone("shell", &arguments).as_deref(),
            Some("git status")
        );
    }

    #[test]
    fn a_tool_with_no_target_returns_none() {
        let arguments = serde_json::json!({ "name": "x" });
        assert!(infer_target_standalone("subagent", &arguments).is_none());
    }

    #[test]
    fn stop_reasons_render_their_wire_names() {
        assert_eq!(StopReason::Completed.as_str(), "end_turn");
        assert_eq!(StopReason::StepLimit.as_str(), "max_model_turns");
        assert_eq!(StopReason::OutputLimit.as_str(), "max_output_tokens");
        assert_eq!(StopReason::Cancelled.as_str(), "cancelled");
    }

    #[test]
    fn only_completion_and_the_step_limit_are_successes() {
        assert!(StopReason::Completed.is_success());
        assert!(StopReason::StepLimit.is_success());
        assert!(!StopReason::OutputLimit.is_success());
        assert!(!StopReason::Refused.is_success());
        assert!(!StopReason::Cancelled.is_success());
        assert!(!StopReason::ContentFilter.is_success());
        assert!(!StopReason::ProviderFailure.is_success());
    }

    #[test]
    fn the_step_limit_notice_names_the_limit() {
        let notice = step_limit_notice(40);
        assert!(notice.contains("40"), "{notice}");
    }
}

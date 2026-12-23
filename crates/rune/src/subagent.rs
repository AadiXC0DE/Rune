//! Synchronous, read-only delegation through the live interactive host.

use std::cell::Cell;
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rune_agent::subagent_role::SubagentRole;
use rune_agent::subagent_tool::{ChildOutcome, Delegate};
use rune_agent::turn::{self, Event, Host, StopReason};
use rune_agent::{
    Admission, Authority, Cancellation, History, SteeringQueue, Subagent, SubagentRequest,
};
use rune_core::budget::{Budget, BudgetSet, LimitName};
use rune_core::config::{Effort, Layer};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::id::SessionId;
use rune_net::message::ToolSpec;
use rune_net::provider::Provider;
use rune_net::transport::Endpoint;
use rune_policy::Outcome;
use rune_term::transcript::{Entry, Speaker};
use rune_tools::{Activity, ExecutionContext, Registry, Tool, ToolOutput};

use crate::agent_board::{AgentState, Board};

/// Settings and paths a child resolves its limits from when it runs another model.
pub type LimitInputs = (rune_core::config::Settings, rune_core::paths::Paths);

/// Steps a child may take when its parent is not capped lower.
pub const CHILD_STEPS: u64 = 64;

/// Registers the `subagent` tool over the tools already in `registry`, and
/// returns the bridge that runs its children.
pub fn register(
    registry: &mut Registry,
    settings: &rune_core::config::Settings,
    paths: &rune_core::paths::Paths,
    workspace: &camino::Utf8Path,
    rules: &rune_policy::RuleSet,
) -> Result<Arc<Bridge>> {
    let mut tools: Vec<String> = registry.names().into_iter().map(str::to_owned).collect();
    tools.push("subagent".to_owned());
    let bridge = Bridge::new(
        Authority {
            mode: settings.permission_mode,
            rules: rules.clone(),
            workspace: workspace.to_owned(),
            roots: std::iter::once(workspace.to_owned())
                .chain(settings.additional_directories.iter().cloned())
                .collect(),
            tools,
            mcp_view: None,
            generation: 0,
        },
        Some((settings.clone(), paths.clone())),
    );
    registry.insert(bridge.registered())?;
    Ok(bridge)
}

thread_local! {
    /// The child whose decision this thread is making, while it makes one.
    ///
    /// A child decides its calls on the thread that runs it, through the
    /// parent's own policy, so the parent can name the child in an approval
    /// it raises without the policy interface knowing children exist.
    static ACTING: Cell<Option<u64>> = const { Cell::new(None) };
}

/// The child deciding a call on this thread, if any.
pub fn acting_child() -> Option<u64> {
    ACTING.with(Cell::get)
}

/// Runs `work` as though a child with this ordinal were deciding a call.
#[cfg(test)]
pub fn with_acting_child<R>(seq: u64, work: impl FnOnce() -> R) -> R {
    let _acting = Acting::enter(Some(seq));
    work()
}

/// Marks this thread as deciding for a child until dropped.
struct Acting(Option<u64>);

impl Acting {
    fn enter(seq: Option<u64>) -> Self {
        Self(ACTING.with(|slot| slot.replace(seq)))
    }
}

impl Drop for Acting {
    fn drop(&mut self) {
        ACTING.with(|slot| slot.set(self.0));
    }
}

/// Shared tool state. Execution borrows the live host rather than caching policy.
pub struct Bridge {
    tool: Subagent,
    children: AtomicU64,
    limit_inputs: Option<LimitInputs>,
    board: Arc<Board>,
}

impl Bridge {
    pub fn new(authority: Authority, limit_inputs: Option<LimitInputs>) -> Arc<Self> {
        Arc::new(Self {
            // Direct registry callers have no parent host. SessionHost supplies
            // its live delegate through call_with_delegate below.
            tool: Subagent::unsupported(authority),
            children: AtomicU64::new(0),
            limit_inputs,
            board: Arc::new(Board::default()),
        })
    }

    /// The children of the current turn, for the terminal.
    pub fn board(&self) -> &Arc<Board> {
        &self.board
    }

    pub fn registered(self: &Arc<Self>) -> Box<dyn Tool> {
        Box::new(Registered(Arc::clone(self)))
    }

    pub fn call(
        &self,
        parent: &(dyn Host + Sync),
        registry: &Registry,
        arguments: &serde_json::Value,
        context: &ExecutionContext,
    ) -> Result<ToolOutput> {
        self.tool.call_with_delegate(
            arguments,
            context,
            &Runner {
                parent,
                registry,
                children: &self.children,
                limit_inputs: self.limit_inputs.as_ref(),
                board: &self.board,
            },
        )
    }
}

struct Registered(Arc<Bridge>);

impl Tool for Registered {
    fn name(&self) -> &'static str {
        "subagent"
    }
    fn description(&self) -> &'static str {
        "Run a read-only child task and return its result. agent names an agent profile \
         or role."
    }
    fn input_schema(&self) -> serde_json::Value {
        let mut schema = self.0.tool.input_schema();
        schema["properties"]["action"]["enum"] = serde_json::json!(["run"]);
        if let Some(action) = schema["properties"]["action"].as_object_mut() {
            action.remove("description");
        }
        if let Some(properties) = schema["properties"].as_object_mut() {
            properties.remove("message");
            properties["agent"]["description"] = serde_json::json!("Role name.");
        }
        schema
    }
    fn activity(&self) -> Activity {
        Activity::Delegate
    }
    fn call(
        &self,
        arguments: &serde_json::Value,
        context: &ExecutionContext,
    ) -> Result<ToolOutput> {
        self.0.tool.call(arguments, context)
    }
}

struct Runner<'a> {
    parent: &'a (dyn Host + Sync),
    registry: &'a Registry,
    children: &'a AtomicU64,
    limit_inputs: Option<&'a LimitInputs>,
    board: &'a Board,
}

/// Returns the context window and output ceiling a child runs `model` with.
///
/// The parent's model keeps the parent's resolved limits; another model is
/// resolved for itself, because the parent's window says nothing about it.
fn child_limits(
    parent: &dyn Host,
    model: &str,
    limit_inputs: Option<&LimitInputs>,
) -> (Option<u64>, Option<u64>) {
    if model == parent.model() {
        return (
            parent.context_window().filter(|window| *window > 0),
            parent.max_output_tokens(),
        );
    }
    limit_inputs.map_or((None, None), |(settings, paths)| {
        let resolved = crate::model_limits::resolve(settings, paths, model, None);
        (resolved.context_window, resolved.max_output)
    })
}

/// What a named role gives a child: instructions, a tool ceiling, and the
/// model and effort it runs with when the request names none.
///
/// Read from an agent profile, `.rune/agents/<name>.md` or the user's agents
/// directory, or from a JSON role, `.rune/agents/<name>.json`. Either can only
/// narrow what the child inherits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Role {
    /// Instructions appended to the parent's.
    pub instructions: String,
    /// Tools to intersect with the inherited set; absent keeps them all.
    pub tools: Option<Vec<String>>,
    /// Model the child runs on unless the request names one.
    pub model: Option<String>,
    /// Effort the child runs with unless the request names one.
    pub effort: Option<Effort>,
}

impl From<SubagentRole> for Role {
    fn from(role: SubagentRole) -> Self {
        Self {
            instructions: role.instructions,
            tools: Some(role.tools),
            model: None,
            effort: None,
        }
    }
}

impl From<rune_core::agent_profile::AgentProfile> for Role {
    fn from(profile: rune_core::agent_profile::AgentProfile) -> Self {
        Self {
            instructions: profile.instructions,
            tools: profile.tools,
            model: profile.model,
            effort: profile.effort,
        }
    }
}

/// Resolves a role name: an agent profile first, then a JSON role.
///
/// When both exist the profile is used, and the returned notice names both
/// files so the one that no longer runs is not mistaken for the one that does.
pub fn load_role(
    workspace: &camino::Utf8Path,
    paths: Option<&rune_core::paths::Paths>,
    name: &str,
) -> Result<(Role, Option<String>)> {
    let trusted =
        paths.is_some_and(|paths| crate::agent_profiles::project_trusted(paths, workspace));
    let config_root = paths.map(|paths| paths.config_root.as_path());
    let Some(profile) = rune_core::agent_profile::load(workspace, config_root, name, trusted)?
    else {
        return SubagentRole::load(workspace, name).map(|role| (role.into(), None));
    };
    let json = workspace
        .join(rune_core::agent_profile::PROJECT_DIR)
        .join(format!("{name}.json"));
    let notice = std::fs::symlink_metadata(&json).is_ok().then(|| {
        format!(
            "subagent role `{name}`: {} is used instead of {json}",
            profile.source
        )
    });
    Ok((profile.into(), notice))
}

impl Runner<'_> {
    fn tools(&self, admission: &Admission, role: Option<&Role>) -> Vec<ToolSpec> {
        self.parent
            .tools()
            .into_iter()
            .filter(|spec| {
                admission.tool_names.contains(&spec.name)
                    && role
                        .and_then(|role| role.tools.as_ref())
                        .is_none_or(|tools| tools.contains(&spec.name))
                    && self
                        .registry
                        .get(&spec.name)
                        .is_some_and(Tool::is_read_only)
            })
            .collect()
    }
}

impl Delegate for Runner<'_> {
    fn delegate(&self, request: &SubagentRequest, admission: &Admission) -> Result<ChildOutcome> {
        self.parent.cancellation().check()?;
        let role = match request.agent.as_deref() {
            Some(name) => {
                let (role, notice) = load_role(
                    &admission.workspace,
                    self.limit_inputs.map(|(_, paths)| paths),
                    name,
                )?;
                if let Some(text) = notice {
                    self.parent.emit(Event::Notice { text });
                }
                Some(role)
            }
            None => None,
        };
        let mut limits = self.parent.limits();
        let cap = limits
            .get(LimitName::SubagentChildren)
            .value()
            .unwrap_or(u64::MAX);
        let seq = self
            .children
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                count.checked_add(1).filter(|next| *next <= cap)
            })
            .map_err(|_| RuneError::new(ErrorCode::LimitExceeded, "subagent child limit reached"))?
            .saturating_add(1);
        let parent_cap = limits
            .get(LimitName::MaxAgentSteps)
            .value()
            .filter(|cap| *cap > 0);
        let steps = match (self.parent.remaining_steps(), parent_cap) {
            (Some(remaining), _) => remaining.clamp(1, CHILD_STEPS),
            (None, Some(cap)) => cap.min(CHILD_STEPS),
            (None, None) => CHILD_STEPS,
        };
        limits.set(
            LimitName::MaxAgentSteps,
            Budget::Bounded(steps),
            Layer::CommandLine,
        )?;
        let tools = self.tools(admission, role.as_ref());
        let brief = request.instructions.as_deref().unwrap_or(
            "Complete the delegated read task and report a concise result to the parent.",
        );
        let mut instructions = self.parent.instructions();
        if let Some(role) = role.as_ref().filter(|role| !role.instructions.is_empty()) {
            instructions.push_str("\n\n");
            instructions.push_str(&role.instructions);
        }
        instructions.push_str("\n\n");
        instructions.push_str(brief);
        let model = request
            .model
            .clone()
            .or_else(|| role.as_ref().and_then(|role| role.model.clone()))
            .unwrap_or_else(|| self.parent.model());
        let (context_window, max_output) = child_limits(self.parent, &model, self.limit_inputs);
        let task = request
            .task
            .clone()
            .ok_or_else(|| RuneError::missing_field("task"))?;
        let name = request
            .agent
            .as_deref()
            .map_or_else(|| format!("child-{seq}"), |role| format!("{role}-{seq}"));
        let cancellation = self.parent.cancellation().child();
        let steering = Arc::new(SteeringQueue::from_limits(&limits));
        self.board.start(
            seq,
            &name,
            &task,
            cancellation.clone(),
            Arc::clone(&steering),
        );
        if self.board.announces() {
            self.parent.emit(Event::Notice {
                text: crate::agent_board::started_notice(&name, &task),
            });
        }
        let child = ChildHost {
            parent: self.parent,
            tools,
            model,
            context_window,
            max_output,
            limit_inputs: self.limit_inputs,
            effort: request
                .effort
                .or_else(|| role.as_ref().and_then(|role| role.effort))
                .unwrap_or_else(|| self.parent.effort()),
            instructions,
            context: self.parent.context(),
            steering,
            cancellation: cancellation.clone(),
            board: Some((self.board, seq)),
            limits,
            images: crate::attachments::ToolImages::default(),
        };
        let mut history = History::new();
        history.push_user(task);
        let finished = run_child_turn(&mut history, &child);
        let state = match &finished {
            Ok((_, None | Some(Stop::Steps))) => AgentState::Done,
            _ => AgentState::Failed,
        };
        let row = self.board.finish(seq, state);
        if self.board.announces()
            && let Some(row) = &row
        {
            self.parent.emit(Event::Notice {
                text: row.ended_notice(),
            });
        }
        // Stopping one child is the user's choice, not a failure of the work:
        // the parent hears that it was stopped, and its own turn goes on.
        if cancellation.is_cancelled_here() && !self.parent.cancellation().is_cancelled() {
            return Err(RuneError::new(
                ErrorCode::Cancelled,
                format!("the user stopped {name}"),
            ));
        }
        let (outcome, stopped) = finished?;
        let id = rune_agent::ChildId {
            session: SessionId::generate(),
            seq,
        };
        Ok(ChildOutcome {
            id,
            label: format!("child-{seq}"),
            // A role is reusable; it is not the name of a persistent child.
            name: None,
            summary: match stopped {
                None => outcome.answer,
                Some(Stop::Steps) => partial_findings("at its step limit", &outcome.answer),
                Some(Stop::Early(why)) => {
                    partial_findings(&format!("early: {why}"), &work_so_far(&outcome))
                }
            },
        })
    }
}

/// Why a child ended before it was done, with something to report.
enum Stop {
    /// It used the steps it was given, and was told which one was the last.
    Steps,
    /// Something else ended it, for this reason.
    Early(String),
}

/// Runs a child's turn and returns it with why it stopped short, if it did.
///
/// A child that did part of its work returns that part, since it is paid for
/// and the parent would only ask for it again. One that did none, or was
/// cancelled, is an error.
fn run_child_turn(
    history: &mut History,
    child: &ChildHost<'_>,
) -> Result<(turn::TurnOutcome, Option<Stop>)> {
    let outcome = turn::run_turn(history, child)?;
    let stopped = match (&outcome.error, outcome.stop_reason) {
        (Some(error), _) if error.code() == ErrorCode::Cancelled => return Err(error.clone()),
        (Some(error), _) => Some(Stop::Early(error.message().to_owned())),
        (None, StopReason::Completed) => None,
        (None, StopReason::StepLimit) => Some(Stop::Steps),
        (None, reason) => Some(Stop::Early(reason.as_str().replace('_', " "))),
    };
    if outcome.steps == 0
        && let Some(Stop::Early(why)) = &stopped
    {
        return Err(RuneError::new(
            ErrorCode::LimitExceeded,
            format!("child stopped: {why}"),
        ));
    }
    Ok((outcome, stopped))
}

/// The result of a child that stopped, `how`, before it was done.
fn partial_findings(how: &str, found: &str) -> String {
    if found.trim().is_empty() {
        format!("child stopped {how}; findings so far: none")
    } else {
        format!("child stopped {how}; findings so far:\n{found}")
    }
}

/// Calls named in the report of a child that stopped early.
const REPORTED_CALLS: usize = 40;

/// Everything a child said, then what it looked at, for one that had no chance
/// to sum up.
fn work_so_far(outcome: &turn::TurnOutcome) -> String {
    let mut parts: Vec<String> = outcome
        .narration
        .iter()
        .filter_map(|entry| match entry {
            turn::Narration::Text(text) if !text.trim().is_empty() => Some(text.trim().to_owned()),
            _ => None,
        })
        .collect();
    let done: Vec<String> = outcome
        .calls
        .iter()
        .filter(|call| call.executed && !call.output.is_error)
        .map(|call| {
            let subject = crate::session::call_subject(&call.call.arguments);
            format!("{} {subject}", call.call.name)
                .trim_end()
                .to_owned()
        })
        .collect();
    if !done.is_empty() {
        let more = done.len().saturating_sub(REPORTED_CALLS);
        let mut line = format!(
            "It had run: {}",
            done.get(..done.len().min(REPORTED_CALLS))
                .unwrap_or_default()
                .join("; ")
        );
        if more > 0 {
            let _ = write!(line, "; and {more} more");
        }
        parts.push(line);
    }
    parts.join("\n\n")
}

struct ChildHost<'a> {
    parent: &'a (dyn Host + Sync),
    tools: Vec<ToolSpec>,
    model: String,
    context_window: Option<u64>,
    max_output: Option<u64>,
    /// The settings the child's model is looked up in.
    limit_inputs: Option<&'a LimitInputs>,
    effort: Effort,
    instructions: String,
    context: ExecutionContext,
    limits: BudgetSet,
    /// Shared with the board, so the user can steer the child while it works.
    steering: Arc<SteeringQueue>,
    /// Cancelled with the parent's turn, or alone when the user stops it.
    cancellation: Cancellation,
    /// Where the child's progress is shown, with its ordinal there.
    board: Option<(&'a Board, u64)>,
    /// Images its tools returned, carried into its own requests.
    images: crate::attachments::ToolImages,
}

impl ChildHost<'_> {
    fn allowed(&self, name: &str) -> bool {
        self.tools.iter().any(|spec| spec.name == name)
            && self.parent.tools().iter().any(|spec| spec.name == name)
    }

    /// The child's ordinal on the board.
    fn seq(&self) -> Option<u64> {
        self.board.map(|(_, seq)| seq)
    }

    /// Counts one request of the child, whatever it was for.
    fn count(&self, usage: &rune_net::stream::Usage) {
        self.parent.record_child_usage(&self.model, usage);
        if let Some((board, seq)) = self.board {
            board.tokens(
                seq,
                usage
                    .input_tokens
                    .unwrap_or(0)
                    .saturating_add(usage.output_tokens.unwrap_or(0)),
            );
        }
    }

    /// Records what the child did in its transcript on the board.
    fn record(&self, event: &Event) {
        let Some((board, seq)) = self.board else {
            return;
        };
        match event {
            Event::TextDelta { delta } => board.text(seq, Speaker::Assistant, delta),
            Event::ReasoningDelta { delta } => board.text(seq, Speaker::Reasoning, delta),
            Event::StepRestarted { .. } => {
                board.entry(seq, Entry::notice("the request was sent again"));
            }
            Event::ToolStarted { call, .. } => {
                let subject = crate::session::call_subject(&call.arguments);
                let text = if subject.is_empty() {
                    call.name.clone()
                } else {
                    format!("{} {subject}", call.name)
                };
                board.entry(seq, Entry::tool(text));
            }
            Event::ToolFinished { call, output, .. } if output.is_error => {
                let line = output.text.lines().next().unwrap_or_default();
                board.entry(seq, Entry::warning(format!("{} failed: {line}", call.name)));
            }
            Event::ToolDenied { call, reason } => {
                board.entry(
                    seq,
                    Entry::warning(format!("{} refused: {reason}", call.name)),
                );
            }
            Event::SteeringApplied { count, .. } => {
                board.entry(
                    seq,
                    Entry::notice(format!("applied {count} steering message(s)")),
                );
            }
            Event::Notice { text } => board.entry(seq, Entry::notice(text.clone())),
            _ => {}
        }
    }
}

impl Host for ChildHost<'_> {
    // The parent records the result, runs the hooks that look at a turn, and
    // starts the only children.
    rune_agent::host_without!(
        pre_compact,
        turn_end,
        answer_note,
        refused,
        journal,
        step_results,
        record_child_usage,
        check_spending
    );

    fn dialect(&self) -> &dyn Provider {
        self.parent.dialect()
    }
    fn endpoint(&self) -> std::borrow::Cow<'_, Endpoint> {
        self.parent.endpoint()
    }
    fn fetch(&self) -> Box<dyn rune_net::fetch::Fetch> {
        self.parent.fetch()
    }
    fn observe_response(&self, outcome: &rune_net::transport::StreamOutcome) {
        self.count(&outcome.usage);
    }
    fn context_replaced(
        &self,
        report: &rune_agent::compaction::CompactionReport,
        _by: Option<&rune_agent::earlier::Earlier>,
    ) {
        self.count(&report.usage);
    }
    fn compaction_abandoned(
        &self,
        usage: &rune_net::stream::Usage,
        _by: Option<&rune_agent::earlier::Earlier>,
    ) {
        self.count(usage);
    }
    fn step_cost(
        &self,
        provider: Option<&str>,
        model: &str,
        usage: &rune_net::stream::Usage,
    ) -> Option<u64> {
        self.parent.step_cost(provider, model, usage)
    }
    fn other_providers(&self) -> Vec<String> {
        self.parent.other_providers()
    }
    fn model(&self) -> String {
        self.model.clone()
    }
    fn effort(&self) -> Effort {
        self.effort
    }
    fn max_output_tokens(&self) -> Option<u64> {
        self.max_output
    }
    fn context_window(&self) -> Option<u64> {
        self.context_window
    }
    fn compaction_model(&self) -> Option<String> {
        self.parent.compaction_model()
    }
    fn compaction_window(&self) -> Option<u64> {
        self.parent.compaction_window()
    }
    fn observed_overflow(&self, model: &str, tokens: u64) {
        self.parent.observed_overflow(model, tokens);
    }
    /// Stops at the parent's spending limit, and keeps the child inside its
    /// window.
    fn prepare_request(
        &self,
        history: &mut History,
        plan: &mut rune_net::provider::RequestPlan,
        client: &dyn rune_net::fetch::Fetch,
    ) -> Result<()> {
        self.images.hydrate(plan);
        // Before compacting, whose summary request costs money too.
        self.parent.check_spending()?;
        let served = self.limit_inputs.and_then(|(settings, paths)| {
            crate::served_window::before_request(self, settings, paths, client, plan)
        });
        let window = served.as_ref().map_or_else(
            || rune_agent::compaction::Window(self.context_window.unwrap_or_default()),
            rune_agent::compaction::ServedWindow::to_fit,
        );
        rune_agent::compaction::auto_compact(history, plan, self, client, window)
            .map(|_| ())
            .map_err(|err| match &served {
                Some(served) => served.explain(err),
                None => err,
            })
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
    fn lowest_effort(&self) -> Effort {
        turn::lowest_accepted_effort(self)
    }
    fn provider_head_timeout_ms(&self) -> Option<u64> {
        self.parent.provider_head_timeout_ms()
    }
    fn retry_policy(&self, max_attempts: usize) -> rune_agent::retry::RetryPolicy {
        self.parent.retry_policy(max_attempts)
    }
    fn stopped_by(&self) -> &'static str {
        self.parent.stopped_by()
    }
    fn concurrent_tool_host(&self, name: &str) -> Option<&(dyn Host + Sync)> {
        // Every tool of a child reads; the parent knows which may run together.
        (self.allowed(name) && self.parent.concurrent_tool_host(name).is_some()).then_some(self)
    }
    fn accepts_images(&self) -> bool {
        if self.model == self.parent.model() {
            return self.parent.accepts_images();
        }
        self.dialect().capabilities().images
            && self.limit_inputs.is_some_and(|(settings, paths)| {
                let mut settings = settings.clone();
                settings.model.clone_from(&self.model);
                crate::provider_setup::cached_vision(&settings, paths).unwrap_or(false)
            })
    }
    fn tool_attachments(&self, result: &turn::CallResult) -> Vec<rune_net::message::ContentPart> {
        self.images.attach(result)
    }
    /// Instruction files of the folders the child works in reach it as they
    /// reach its parent.
    fn step_appendix(
        &self,
        history: &History,
        results: &[turn::CallResult],
    ) -> Option<turn::Appendix> {
        let (settings, _) = self.limit_inputs?;
        settings
            .context
            .then(|| {
                crate::context_watch::scoped_rules(
                    history,
                    results,
                    self.context.workspace(),
                    &self.limits,
                )
            })
            .flatten()
    }
    fn instructions(&self) -> String {
        self.instructions.clone()
    }
    fn tools(&self) -> Vec<ToolSpec> {
        self.tools.clone()
    }
    fn fast_mode(&self) -> bool {
        self.parent.fast_mode()
    }
    fn cache_key(&self) -> Option<String> {
        self.parent.cache_key()
    }
    /// A child sends its own instructions and history, so it is a conversation
    /// of its own.
    fn conversation(&self) -> Option<String> {
        let parent = self.parent.conversation()?;
        let seq = self.seq().unwrap_or(0);
        Some(rune_net::providers::conversation_named(&format!(
            "{parent}/{seq}"
        )))
    }
    fn temperature(&self) -> Option<f64> {
        self.parent.temperature()
    }
    fn provider_order(&self) -> Vec<String> {
        self.parent.provider_order()
    }
    fn provider_strict(&self) -> bool {
        self.parent.provider_strict()
    }
    fn compat(
        &self,
        model: &str,
    ) -> (
        rune_net::compat::EndpointCompat,
        rune_net::compat::ModelTraits,
    ) {
        self.parent.compat(model)
    }
    // Child deltas and finish events belong to the child, not the parent's
    // transcript or recorder: they go to the child's own lines on the board,
    // and the parent displays and records the returned tool result.
    fn emit(&self, event: Event) {
        self.record(&event);
    }
    fn tool_activity(&self, name: &str) -> Option<Activity> {
        self.parent.tool_activity(name)
    }
    fn tool_permission_target(&self, name: &str, arguments: &serde_json::Value) -> Option<String> {
        self.parent.tool_permission_target(name, arguments)
    }
    fn decide(&self, name: &str, target: Option<&str>) -> (Outcome, String) {
        if !self.allowed(name) {
            return (
                Outcome::Deny,
                "tool is outside the child's inherited allowlist".to_owned(),
            );
        }
        let _acting = Acting::enter(self.seq());
        self.parent.decide(name, target)
    }
    fn decide_with_arguments(
        &self,
        name: &str,
        target: Option<&str>,
        arguments: &serde_json::Value,
    ) -> (Outcome, String) {
        if !self.allowed(name) {
            return self.decide(name, target);
        }
        let _acting = Acting::enter(self.seq());
        self.parent.decide_with_arguments(name, target, arguments)
    }
    fn pre_tool_outcome(&self, call: &turn::PreparedCall) -> Result<turn::PreToolOutcome> {
        self.parent.pre_tool_outcome(call)
    }

    fn post_tool_effect(&self, result: &turn::CallResult) -> Option<turn::PostToolEffect> {
        self.parent.post_tool_effect(result)
    }

    fn execute(&self, name: &str, arguments: &serde_json::Value) -> Result<ToolOutput> {
        self.execute_with_context(name, arguments, &self.context)
    }
    fn execute_with_context(
        &self,
        name: &str,
        arguments: &serde_json::Value,
        context: &ExecutionContext,
    ) -> Result<ToolOutput> {
        if !self.allowed(name) {
            return Err(RuneError::new(
                ErrorCode::PermissionDenied,
                "tool is outside the child's inherited allowlist",
            ));
        }
        self.cancellation.check()?;
        context.check_cancelled()?;
        self.parent.execute_with_context(name, arguments, context)
    }
    fn context(&self) -> ExecutionContext {
        self.context.fork()
    }
    fn objective_tokens_remaining(&self) -> Option<u64> {
        self.parent.objective_tokens_remaining()
    }
    fn account_objective_tokens(&self, tokens: u64) -> Result<()> {
        self.parent.account_objective_tokens(tokens)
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use camino::Utf8PathBuf;
    use rune_core::config::PermissionMode;
    use rune_policy::RuleSet;
    use std::sync::Mutex;

    struct Parent {
        endpoint: Endpoint,
        context: ExecutionContext,
        tools: Mutex<Vec<ToolSpec>>,
        executed: AtomicU64,
        cancellation: Cancellation,
        steering: SteeringQueue,
        limits: BudgetSet,
        objective_remaining: Mutex<Option<u64>>,
    }

    impl Host for Parent {
        rune_agent::host_without!(
            effort,
            fast_mode,
            provider_order,
            provider_strict,
            compat,
            prepare_request,
            compact_now,
            observed_overflow,
            context_replaced,
            compaction_abandoned,
            observe_response,
            pre_compact,
            turn_end,
            answer_note,
            refused,
            step_appendix,
            journal,
            step_results,
            record_child_usage,
            check_spending,
            step_cost,
            other_providers,
            pre_tool_outcome,
            post_tool_effect,
            retry_policy,
            tool_attachments,
            accepts_images,
            provider_head_timeout_ms,
            cache_key,
            conversation,
            temperature
        );

        fn dialect(&self) -> &dyn Provider {
            &rune_net::chat_completions::ChatCompletions
        }
        fn endpoint(&self) -> std::borrow::Cow<'_, Endpoint> {
            std::borrow::Cow::Borrowed(&self.endpoint)
        }
        fn model(&self) -> String {
            "fixture".to_owned()
        }
        fn context_window(&self) -> Option<u64> {
            Some(50_000)
        }
        fn max_output_tokens(&self) -> Option<u64> {
            Some(5_000)
        }
        fn instructions(&self) -> String {
            String::new()
        }
        fn tools(&self) -> Vec<ToolSpec> {
            self.tools.lock().expect("tools").clone()
        }
        fn emit(&self, _event: Event) {}
        fn execute(&self, _name: &str, _arguments: &serde_json::Value) -> Result<ToolOutput> {
            self.executed.fetch_add(1, Ordering::Relaxed);
            Ok(ToolOutput::success("executed"))
        }
        fn decide(&self, _name: &str, target: Option<&str>) -> (Outcome, String) {
            (
                if target == Some("secret.txt") {
                    Outcome::Deny
                } else {
                    Outcome::Allow
                },
                "parent policy".to_owned(),
            )
        }
        fn context(&self) -> ExecutionContext {
            self.context.fork()
        }
        fn limits(&self) -> BudgetSet {
            self.limits.clone()
        }
        fn objective_tokens_remaining(&self) -> Option<u64> {
            *self.objective_remaining.lock().expect("budget")
        }
        fn account_objective_tokens(&self, tokens: u64) -> Result<()> {
            if let Some(remaining) = self.objective_remaining.lock().expect("budget").as_mut() {
                *remaining = remaining.saturating_sub(tokens);
            }
            Ok(())
        }
        fn cancellation(&self) -> Cancellation {
            self.cancellation.clone()
        }
        fn steering(&self) -> &SteeringQueue {
            &self.steering
        }
    }

    fn parent() -> Parent {
        let mut registry = Registry::new();
        registry
            .insert(Box::new(rune_tools::ReadFile::new()))
            .expect("read tool");
        Parent {
            endpoint: Endpoint::new("https://example.invalid", "fixture"),
            context: ExecutionContext::new(Utf8PathBuf::from("/workspace")).with_offline(true),
            tools: Mutex::new(registry.all_schemas()),
            executed: AtomicU64::new(0),
            cancellation: Cancellation::new(),
            steering: SteeringQueue::new(4),
            limits: BudgetSet::new(),
            objective_remaining: Mutex::new(None),
        }
    }

    fn read_authority(parent: &Parent) -> Authority {
        Authority {
            mode: PermissionMode::Auto,
            rules: RuleSet::new(),
            workspace: parent.context.workspace.clone(),
            roots: vec![parent.context.workspace.clone()],
            tools: vec!["read_file".to_owned()],
            mcp_view: None,
            generation: 0,
        }
    }

    #[test]
    fn a_child_at_its_step_limit_returns_its_findings() {
        // Every step but the last calls a tool; the last one, told it is the
        // last, answers.
        let mut turns: Vec<rune_testkit::scripted::Turn> = (1..CHILD_STEPS)
            .map(|index| {
                rune_testkit::scripted::Turn::call(
                    &format!("call_{index}"),
                    "read_file",
                    &format!(r#"{{"path":"f{index}.rs"}}"#),
                )
            })
            .collect();
        turns.push(rune_testkit::scripted::Turn::text(
            "the parser is in lex.rs",
        ));
        let provider = rune_testkit::scripted::ScriptedProvider::start(turns);
        let mut parent = parent();
        parent.endpoint = Endpoint::new(provider.base_url(), "fixture");
        let mut registry = Registry::new();
        registry
            .insert(Box::new(rune_tools::ReadFile::new()))
            .expect("read");
        let children = AtomicU64::new(0);
        let runner = Runner {
            parent: &parent,
            registry: &registry,
            children: &children,
            limit_inputs: None,
            board: &Board::default(),
        };
        let request = SubagentRequest::decode(&serde_json::json!({
            "action": "run",
            "task": "find the parser",
        }))
        .expect("request");
        let outcome = runner
            .delegate(&request, &Admission::capture(&read_authority(&parent)))
            .expect("partial findings");
        assert!(
            outcome
                .summary
                .starts_with("child stopped at its step limit; findings so far:\n"),
            "{}",
            outcome.summary
        );
        assert!(outcome.summary.contains("lex.rs"), "{}", outcome.summary);
        assert_eq!(
            u64::try_from(provider.request_count()).expect("count"),
            CHILD_STEPS
        );
        assert_eq!(
            partial_findings("at its step limit", "  "),
            "child stopped at its step limit; findings so far: none"
        );
    }

    #[test]
    fn a_child_offers_only_read_only_tools() {
        let parent = parent();
        let mut registry = Registry::new();
        registry
            .insert(Box::new(rune_tools::ReadFile::new()))
            .expect("read");
        registry
            .insert(Box::new(rune_tools::WriteFile::new()))
            .expect("write");
        *parent.tools.lock().expect("tools") = registry.all_schemas();
        let mut authority = read_authority(&parent);
        authority.tools.push("write_file".to_owned());
        let children = AtomicU64::new(0);
        let runner = Runner {
            parent: &parent,
            registry: &registry,
            children: &children,
            limit_inputs: None,
            board: &Board::default(),
        };
        let names: Vec<String> = runner
            .tools(&Admission::capture(&authority), None)
            .into_iter()
            .map(|spec| spec.name)
            .collect();
        assert_eq!(names, ["read_file"]);
    }

    #[test]
    fn a_child_inherits_limits_for_the_same_model_and_resolves_another() {
        let parent = parent();
        assert_eq!(
            child_limits(&parent, "fixture", None),
            (Some(50_000), Some(5_000))
        );
        // Another model without anything to resolve from is unknown, not the
        // parent's window.
        assert_eq!(child_limits(&parent, "other", None), (None, None));
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_str().expect("utf8");
        let inputs: LimitInputs = (
            rune_core::config::Settings {
                context_window_override: Some(64_000),
                max_output_override: Some(6_400),
                ..rune_core::config::Settings::default()
            },
            rune_core::paths::Paths::resolve(Some(root), None, None, None, Some(root)),
        );
        assert_eq!(
            child_limits(&parent, "other", Some(&inputs)),
            (Some(64_000), Some(6_400))
        );
    }

    #[test]
    fn a_child_charges_the_parent_objective_and_cannot_continue_after_exhaustion() {
        let parent = parent();
        *parent.objective_remaining.lock().expect("budget") = Some(15);
        let child = ChildHost {
            parent: &parent,
            tools: parent.tools(),
            model: parent.model(),
            context_window: None,
            limit_inputs: None,
            max_output: None,
            effort: Effort::Auto,
            instructions: String::new(),
            context: parent.context(),
            limits: parent.limits(),
            steering: Arc::new(SteeringQueue::new(4)),
            cancellation: parent.cancellation.child(),
            board: None,
            images: crate::attachments::ToolImages::default(),
        };
        assert_eq!(child.objective_tokens_remaining(), Some(15));
        let mut plan = rune_net::provider::RequestPlan::new(child.model());
        let accounting = turn::ObjectiveAccounting::begin(&child, &mut plan).expect("begin");
        accounting
            .finish(
                &child,
                Some(rune_net::stream::Usage {
                    input_tokens: Some(10),
                    output_tokens: Some(5),
                    ..rune_net::stream::Usage::default()
                }),
            )
            .expect("shared charge");
        assert_eq!(parent.objective_tokens_remaining(), Some(0));
        let mut history = History::new();
        history.push_user("continue");
        let outcome = turn::run_turn(&mut history, &child).expect("no provider request");
        assert_eq!(outcome.stop_reason, StopReason::ObjectiveBudget);
        assert_eq!(outcome.steps, 0);
    }

    #[test]
    fn direct_child_execution_enforces_the_allowlist_even_when_parent_policy_allows() {
        let parent = parent();
        let child = ChildHost {
            parent: &parent,
            tools: parent.tools(),
            model: parent.model(),
            context_window: None,
            limit_inputs: None,
            max_output: None,
            effort: Effort::Auto,
            instructions: String::new(),
            context: parent.context(),
            limits: parent.limits(),
            steering: Arc::new(SteeringQueue::new(4)),
            cancellation: parent.cancellation.child(),
            board: None,
            images: crate::attachments::ToolImages::default(),
        };
        assert!(child.context().offline);
        assert_eq!(
            child.decide("read_file", Some("secret.txt")).0,
            Outcome::Deny
        );
        for name in ["write_file", "shell", "subagent", "unadvertised_read"] {
            assert_eq!(parent.decide(name, None).0, Outcome::Allow);
            assert_eq!(child.decide(name, None).0, Outcome::Deny);
            assert_eq!(
                child
                    .execute(name, &serde_json::json!({}))
                    .expect_err("refused")
                    .code(),
                ErrorCode::PermissionDenied
            );
        }
        assert_eq!(parent.executed.load(Ordering::Relaxed), 0);
        child
            .execute("read_file", &serde_json::json!({}))
            .expect("inherited read");
        assert_eq!(parent.executed.load(Ordering::Relaxed), 1);
        parent.tools.lock().expect("tools").clear();
        assert_eq!(
            child
                .execute("read_file", &serde_json::json!({}))
                .expect_err("removed tool")
                .code(),
            ErrorCode::PermissionDenied
        );
        assert_eq!(parent.executed.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn child_schemas_intersect_admission_parent_advertisement_and_read_only_registry() {
        let parent = parent();
        let mut registry = Registry::new();
        registry
            .insert(Box::new(rune_tools::ReadFile::new()))
            .expect("read");
        registry
            .insert(Box::new(rune_tools::WriteFile::new()))
            .expect("write");
        let mut authority = Authority {
            mode: PermissionMode::Auto,
            rules: RuleSet::new(),
            workspace: parent.context.workspace.clone(),
            roots: vec![parent.context.workspace.clone()],
            tools: vec!["read_file".to_owned(), "write_file".to_owned()],
            mcp_view: None,
            generation: 0,
        };
        let children = AtomicU64::new(0);
        let runner = Runner {
            parent: &parent,
            registry: &registry,
            children: &children,
            limit_inputs: None,
            board: &Board::default(),
        };
        *parent.tools.lock().expect("tools") = registry.all_schemas();
        let offered = runner.tools(&Admission::capture(&authority), None);
        assert_eq!(
            offered
                .iter()
                .map(|spec| spec.name.as_str())
                .collect::<Vec<_>>(),
            ["read_file"]
        );
        authority.tools.retain(|name| name != "read_file");
        assert!(
            runner
                .tools(&Admission::capture(&authority), None)
                .is_empty()
        );
        authority.tools.push("read_file".to_owned());
        parent
            .tools
            .lock()
            .expect("tools")
            .retain(|spec| spec.name != "read_file");
        assert!(
            runner
                .tools(&Admission::capture(&authority), None)
                .is_empty()
        );
    }

    #[test]
    fn fixture_role_can_only_narrow_inherited_tools_and_keeps_parent_policy() {
        let temp = tempfile::tempdir().expect("workspace");
        let root = Utf8PathBuf::from_path_buf(temp.path().to_owned()).expect("UTF-8");
        std::fs::create_dir_all(root.join(".rune/agents")).expect("roles");
        std::fs::write(
            root.join(".rune/agents/reviewer.json"),
            r#"{"instructions":"Review without changing files.","tools":["read_file","write_file","glob_files","subagent"]}"#,
        )
        .expect("fixture role");
        let role = Role::from(SubagentRole::load(&root, "reviewer").expect("role"));
        let parent = parent();
        let mut registry = Registry::new();
        registry
            .insert(Box::new(rune_tools::ReadFile::new()))
            .expect("read");
        registry
            .insert(Box::new(rune_tools::WriteFile::new()))
            .expect("write");
        registry
            .insert(Box::new(rune_tools::GlobFiles::new()))
            .expect("glob");
        *parent.tools.lock().expect("tools") = registry.all_schemas();
        let authority = Authority {
            mode: PermissionMode::Auto,
            rules: RuleSet::new(),
            workspace: parent.context.workspace.clone(),
            roots: vec![parent.context.workspace.clone()],
            // glob_files is registered and read-only, but not inherited.
            tools: vec!["read_file".to_owned(), "write_file".to_owned()],
            mcp_view: None,
            generation: 0,
        };
        let children = AtomicU64::new(0);
        let runner = Runner {
            parent: &parent,
            registry: &registry,
            children: &children,
            limit_inputs: None,
            board: &Board::default(),
        };
        let admission = Admission::capture(&authority);
        let tools = runner.tools(&admission, Some(&role));
        assert_eq!(
            tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            ["read_file"]
        );
        let child = ChildHost {
            parent: &parent,
            tools,
            model: parent.model(),
            context_window: None,
            limit_inputs: None,
            max_output: None,
            effort: Effort::Auto,
            instructions: role.instructions.clone(),
            context: parent.context(),
            limits: parent.limits(),
            steering: Arc::new(SteeringQueue::new(4)),
            cancellation: parent.cancellation.child(),
            board: None,
            images: crate::attachments::ToolImages::default(),
        };
        assert_eq!(
            child.decide("read_file", Some("secret.txt")).0,
            Outcome::Deny
        );
        assert_eq!(
            child.decide("read_file", Some("public.txt")).0,
            Outcome::Allow
        );
        for name in ["write_file", "glob_files", "subagent"] {
            assert_eq!(child.decide(name, None).0, Outcome::Deny);
            assert_eq!(
                child
                    .execute(name, &serde_json::json!({}))
                    .expect_err("role cannot grant")
                    .code(),
                ErrorCode::PermissionDenied
            );
        }
        assert_eq!(parent.executed.load(Ordering::Relaxed), 0);
        let empty_role = Role::from(SubagentRole {
            instructions: "Think only".to_owned(),
            tools: Vec::new(),
        });
        assert!(runner.tools(&admission, Some(&empty_role)).is_empty());
    }

    #[test]
    fn child_limit_and_cancellation_refuse_before_any_provider_request() {
        let mut parent = parent();
        parent
            .limits
            .set(
                LimitName::SubagentChildren,
                Budget::Bounded(0),
                Layer::CommandLine,
            )
            .expect("zero children");
        let bridge = Bridge::new(
            Authority {
                mode: PermissionMode::Auto,
                rules: RuleSet::new(),
                workspace: parent.context.workspace.clone(),
                roots: vec![parent.context.workspace.clone()],
                tools: vec!["subagent".to_owned(), "read_file".to_owned()],
                mcp_view: None,
                generation: 0,
            },
            None,
        );
        let arguments = serde_json::json!({"action": "run", "task": "read"});
        let output = bridge
            .call(&parent, &Registry::new(), &arguments, &parent.context)
            .expect("tool failure");
        assert!(output.is_error);
        assert!(output.text.contains("child limit"), "{}", output.text);
        assert_eq!(bridge.children.load(Ordering::Relaxed), 0);
        parent.cancellation.cancel();
        let output = bridge
            .call(&parent, &Registry::new(), &arguments, &parent.context)
            .expect("tool failure");
        assert!(output.is_error);
        assert!(output.text.contains("cancelled"), "{}", output.text);
        assert_eq!(bridge.children.load(Ordering::Relaxed), 0);
    }
}

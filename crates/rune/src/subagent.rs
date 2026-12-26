//! Delegation through the live host: a child reads the project, or changes
//! files in a working copy of its own.

mod background;
mod copy;
mod model;

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rune_agent::acting::{Acting, Actor};
use rune_agent::subagent_role::SubagentRole;
use rune_agent::subagent_tool::{ChildOutcome, Delegate};
use rune_agent::turn::{self, Event, Host, StopReason};
use rune_agent::{
    Admission, Authority, Cancellation, History, SteeringQueue, Subagent, SubagentRequest,
};
use rune_core::agent_profile::Approval;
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
use crate::other_provider::Connection;

use background::Background;
pub use copy::InCopy;
use copy::{ChildCopy, Settled, WRITERS};
pub use model::problem as model_problem;

/// Settings and paths a child resolves its limits from when it runs another model.
pub type LimitInputs = (rune_core::config::Settings, rune_core::paths::Paths);

/// Most finished children whose conversation is kept, to be continued.
const KEPT_CHILDREN: usize = 8;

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

/// What a host adds so that its children can change files.
pub trait Home: Sync {
    /// Runs one allowed call of a child in its working copy, which `context`
    /// describes, with the tools given.
    fn run_in_copy(
        &self,
        tools: &Registry,
        name: &str,
        arguments: &serde_json::Value,
        context: &ExecutionContext,
    ) -> Result<ToolOutput> {
        tools.call(name, arguments, context)
    }

    /// Called right before the changes of the child called `by` are written to
    /// the project, so undo can take them back. `files` are all of them,
    /// `existing` those that are there now and would be lost.
    fn before_changes(&self, _by: &str, _existing: &[String], _files: &[String]) {}

    /// Called when those files are changed.
    fn after_changes(&self, _files: &[String]) {}

    /// Shows what came of a child that worked in the background, as the model
    /// is told of it.
    fn child_returned(&self, host: &dyn Host, name: &str, output: &ToolOutput) {
        let files = output.changes.as_ref().map_or(0, |done| done.files.len());
        host.emit(Event::Notice {
            text: match files {
                0 => format!("agent {name} returned its result"),
                1 => format!("agent {name} returned its result and changed 1 file"),
                _ => format!("agent {name} returned its result and changed {files} files"),
            },
        });
    }
}

/// Runs a turn whose children may work in the background. None of them is left
/// when it returns.
pub fn run_turn(
    history: &mut History,
    host: &(dyn Host + Sync),
    home: &dyn Home,
    registry: &Registry,
    bridge: Option<&Bridge>,
) -> Result<turn::TurnOutcome> {
    match bridge {
        Some(bridge) => {
            bridge.with_background(host, home, registry, || turn::run_turn(history, host))
        }
        None => turn::run_turn(history, host),
    }
}

/// Shared tool state. Execution borrows the live host rather than caching policy.
pub struct Bridge {
    tool: Subagent,
    children: AtomicU64,
    limit_inputs: Option<LimitInputs>,
    board: Arc<Board>,
    /// Held while one call is decided. A host keeps what an approval shows in
    /// one place, which children deciding at once would write over.
    deciding: Mutex<()>,
    /// Held while changes come back, so two children never do at once.
    returning: Mutex<()>,
    /// The children that can be continued, the latest last, and the ordinals of
    /// those at work.
    known: Mutex<Known>,
    background: Background,
    /// The models the user was told children run on.
    told: Mutex<rune_core::SortedSet<String>>,
}

/// The children of a session as [`Bridge`] remembers them.
#[derive(Default)]
struct Known {
    kept: Vec<Child>,
    working: Vec<u64>,
}

/// A child between two tasks: what it is, and what it has seen and done.
struct Child {
    seq: u64,
    name: String,
    role: Option<Role>,
    /// The model it runs on. None after its session moved to another provider,
    /// which may not have it: it then goes on with its parent's.
    model: Option<String>,
    /// The way to its model, when another provider than the parent's serves it.
    elsewhere: Option<Arc<Connection>>,
    /// Its model and provider as a person reads them, when they are not the
    /// parent's.
    runs_on: Option<String>,
    /// Whether the agent is told of them, as [`model::Choice::set`] says.
    set: bool,
    effort: Effort,
    /// Its instructions, without what is said of its copy.
    instructions: String,
    writes: bool,
    history: History,
    /// The images its history refers to.
    images: Arc<crate::attachments::ToolImages>,
    /// The copy with work that is not in the project.
    copy: Option<ChildCopy>,
    /// Where its copies are.
    place: Option<String>,
}

impl Child {
    /// What it runs on, when that is worth telling the agent.
    fn told_model(&self) -> Option<&str> {
        self.runs_on.as_deref().filter(|_| self.set)
    }
}

/// A child with a task to do, ready to run on any thread.
struct Job {
    child: Child,
    tools: Vec<ToolSpec>,
    limits: BudgetSet,
    cancellation: Cancellation,
    steering: Arc<SteeringQueue>,
}

/// A child whose work ended, before anything of it reached the project.
struct Ran {
    child: Child,
    /// Its answer, and why it stopped short if it did.
    finished: Result<(turn::TurnOutcome, Option<Stop>)>,
    /// Whether the user stopped it.
    stopped: bool,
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
            deciding: Mutex::new(()),
            returning: Mutex::new(()),
            known: Mutex::default(),
            background: Background::default(),
            told: Mutex::default(),
        })
    }

    /// Forgets the children that ended, as another conversation starts. Work
    /// they left stays where they said it is.
    pub fn forget(&self) {
        self.known().kept.clear();
        self.background.forget();
    }

    /// Takes over the children of the bridge the same session had before it moved
    /// to another provider.
    pub fn go_on_from(&self, before: &Self) {
        self.children
            .fetch_max(before.children.load(Ordering::Relaxed), Ordering::Relaxed);
        let mut kept = std::mem::take(&mut before.known().kept);
        // One on a provider of its own does not depend on the session's.
        for child in kept.iter_mut().filter(|child| child.elsewhere.is_none()) {
            child.model = None;
            child.runs_on = None;
        }
        self.known().kept = kept;
        self.background.go_on_from(&before.background);
    }

    fn known(&self) -> MutexGuard<'_, Known> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits for the call another child or the parent is deciding.
    pub fn one_decision(&self) -> MutexGuard<'_, ()> {
        self.deciding.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The children of the current turn, for the terminal.
    pub fn board(&self) -> &Arc<Board> {
        &self.board
    }

    pub fn registered(self: &Arc<Self>) -> Box<dyn Tool> {
        let advice = self
            .limit_inputs
            .as_ref()
            .and_then(|(settings, _)| model::advice(settings));
        Box::new(Registered {
            bridge: Arc::clone(self),
            description: joined(DESCRIPTION, " ", &advice.unwrap_or_default()),
        })
    }

    pub fn call(
        &self,
        parent: &(dyn Host + Sync),
        home: &dyn Home,
        registry: &Registry,
        arguments: &serde_json::Value,
        context: &ExecutionContext,
    ) -> Result<ToolOutput> {
        self.tool.call_with_delegate(
            arguments,
            context,
            &Runner {
                parent,
                home,
                registry,
                bridge: self,
            },
        )
    }
}

struct Registered {
    bridge: Arc<Bridge>,
    description: String,
}

/// Says what the fields mean as well: once here takes less of the first request
/// than a description beside each.
const DESCRIPTION: &str = "Run a child task and return its result. It only reads; write: edit \
     files in a copy, brought back when done. continue: earlier child, e.g. child-1. background: \
     return now, the result follows. agent: profile or role.";

impl Tool for Registered {
    fn name(&self) -> &'static str {
        "subagent"
    }
    fn description(&self) -> &str {
        &self.description
    }
    /// A call names a target only when it would send work to a provider the user
    /// has not chosen: the rest is decided by what the child then does.
    fn permission_target(&self, arguments: &serde_json::Value) -> Option<String> {
        let (settings, _) = self.bridge.limit_inputs.as_ref()?;
        model::asked_about(settings, arguments)
    }
    fn input_schema(&self) -> serde_json::Value {
        let mut schema = self.bridge.tool.input_schema();
        schema["properties"]["action"]["enum"] = serde_json::json!(["run"]);
        if let Some(properties) = schema["properties"].as_object_mut() {
            properties.remove("message");
            for property in properties
                .values_mut()
                .filter_map(|value| value.as_object_mut())
            {
                property.remove("description");
            }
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
        self.bridge.tool.call(arguments, context)
    }
}

struct Runner<'a> {
    parent: &'a (dyn Host + Sync),
    home: &'a dyn Home,
    registry: &'a Registry,
    bridge: &'a Bridge,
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
    /// Whether a file of the project says all this, which may not send work to
    /// another provider.
    pub of_the_project: bool,
}

impl From<SubagentRole> for Role {
    fn from(role: SubagentRole) -> Self {
        Self {
            instructions: role.instructions,
            tools: Some(role.tools),
            model: None,
            effort: None,
            of_the_project: true,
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
            of_the_project: profile.origin == rune_core::agent_profile::Origin::Project,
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
    let approved = paths.map(|paths| crate::agent_profiles::approvals(paths, workspace));
    let approvals = |name: &str, text: &str| {
        approved
            .as_ref()
            .map_or(Approval::None, |approved| approved(name, text))
    };
    let config_root = paths.map(|paths| paths.config_root.as_path());
    let Some(profile) = rune_core::agent_profile::load(workspace, config_root, name, &approvals)?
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
    fn tools(&self, admission: &Admission, role: Option<&Role>, writes: bool) -> Vec<ToolSpec> {
        self.parent
            .tools()
            .into_iter()
            .filter(|spec| {
                admission.tool_names.contains(&spec.name)
                    && role
                        .and_then(|role| role.tools.as_ref())
                        .is_none_or(|tools| tools.contains(&spec.name))
                    && self.registry.get(&spec.name).is_some_and(|tool| {
                        tool.is_read_only() || (writes && WRITERS.contains(&spec.name.as_str()))
                    })
            })
            .collect()
    }

    /// Gives a child that changes files its working copy, and returns what it
    /// has to be told of it.
    fn give_copy(&self, child: &mut Child, tools: &[ToolSpec]) -> Result<String> {
        if !tools
            .iter()
            .any(|spec| WRITERS.contains(&spec.name.as_str()))
        {
            return Err(RuneError::new(
                ErrorCode::PermissionDenied,
                "no tool that changes files is offered here, so a child cannot have one",
            ));
        }
        if let Some(copy) = &mut child.copy {
            return copy.catch_up(self.parent);
        }
        let (_, paths) = self.bridge.limit_inputs.as_ref().ok_or_else(|| {
            RuneError::new(
                ErrorCode::Unsupported,
                "children cannot change files in this run",
            )
        })?;
        let cancellation = self.parent.cancellation();
        let place = child.place.as_deref();
        let copy = ChildCopy::make(paths, self.parent, &child.name, place, &|| {
            cancellation.check()
        })?;
        child.place = Some(copy.place().to_owned());
        child.copy = Some(copy);
        Ok(String::new())
    }

    /// Puts what a child changed into the project, or says why not.
    fn settle_copy(&self, child: &mut Child, completed: bool) -> Settled {
        let Some(copy) = child.copy.take() else {
            return Settled::default();
        };
        let _one = self
            .bridge
            .returning
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (settled, kept) = copy.settle(self.parent, self.home, &child.name, completed);
        child.copy = kept;
        if child.copy.is_some() {
            // Told to the person as well: the turn may end before the model
            // says a word about it.
            self.parent.emit(Event::Notice {
                text: format!(
                    "subagent {}: {}",
                    crate::agent_board::called(&child.name),
                    settled.note
                ),
            });
        }
        settled
    }

    /// A child that has not worked yet.
    fn new_child(&self, request: &SubagentRequest, admission: &Admission) -> Result<Child> {
        let role = match request.agent.as_deref() {
            Some(name) => {
                let paths = self.bridge.limit_inputs.as_ref().map(|(_, paths)| paths);
                let (role, notice) = load_role(&admission.workspace, paths, name)?;
                if let Some(text) = notice {
                    self.parent.emit(Event::Notice { text });
                }
                Some(role)
            }
            None => None,
        };
        // Before it is counted as started: a model that cannot be used starts none.
        let choice = self.choose(request, role.as_ref())?;
        let effort = self.effort_for(request, role.as_ref(), &choice);
        let cap = self
            .parent
            .limits()
            .get(LimitName::SubagentChildren)
            .value()
            .unwrap_or(u64::MAX);
        let seq = self
            .bridge
            .children
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                count.checked_add(1).filter(|next| *next <= cap)
            })
            .map_err(|_| RuneError::new(ErrorCode::LimitExceeded, "subagent child limit reached"))?
            .saturating_add(1);
        let writes = request.write == Some(true);
        let brief = request.instructions.as_deref().unwrap_or(if writes {
            "Complete the delegated task and report a concise result to the parent."
        } else {
            "Complete the delegated read task and report a concise result to the parent."
        });
        let mut instructions = self.parent.instructions();
        if let Some(role) = role.as_ref().filter(|role| !role.instructions.is_empty()) {
            instructions.push_str("\n\n");
            instructions.push_str(&role.instructions);
        }
        instructions.push_str("\n\n");
        instructions.push_str(brief);
        Ok(Child {
            seq,
            name: request
                .agent
                .as_deref()
                .map_or_else(|| format!("child-{seq}"), |role| format!("{role}-{seq}")),
            model: Some(choice.model.unwrap_or_else(|| self.parent.model())),
            elsewhere: choice.elsewhere,
            runs_on: choice.name,
            set: choice.set,
            effort,
            role,
            instructions,
            writes,
            history: History::new(),
            images: Arc::default(),
            copy: None,
            place: None,
        })
    }

    /// Takes an earlier child out of the kept ones. It goes by the name it was
    /// reported under, `child-3`, or the one of its role, `reviewer-3`.
    fn earlier_child(&self, name: &str) -> Result<Child> {
        let mut known = self.bridge.known();
        let seq = name.rsplit('-').next().and_then(|seq| seq.parse().ok());
        let is_it = |child: &Child| Some(child.seq) == seq;
        if let Some(index) = known.kept.iter().position(is_it) {
            return Ok(known.kept.remove(index));
        }
        if seq.is_some_and(|seq| known.working.contains(&seq)) {
            return Err(RuneError::new(
                ErrorCode::InvalidState,
                format!("{name} is still at work; its result comes first"),
            ));
        }
        let names: Vec<String> = known
            .kept
            .iter()
            .map(|child| format!("child-{}", child.seq))
            .collect();
        Err(RuneError::new(
            ErrorCode::NotFound,
            format!("no child `{name}` can be continued in this run"),
        )
        .with_hint(if names.is_empty() {
            "start a new one without `continue`".to_owned()
        } else {
            format!("the ones that can are {}", names.join(", "))
        }))
    }

    /// Makes a child ready for the task of `request`.
    fn prepare(&self, request: &SubagentRequest, admission: &Admission) -> Result<Job> {
        self.parent.cancellation().check()?;
        let task = request
            .task
            .clone()
            .ok_or_else(|| RuneError::missing_field("task"))?;
        let mut child = match request.resume.as_deref() {
            Some(name) => self.earlier_child(name)?,
            None => self.new_child(request, admission)?,
        };
        child.writes = request.write.unwrap_or(child.writes);
        match self.make_ready(&mut child, &task, admission) {
            Ok((tools, limits)) => {
                let cancellation = self.parent.cancellation().child();
                let steering = Arc::new(SteeringQueue::from_limits(&limits));
                self.bridge.known().working.push(child.seq);
                let board = &self.bridge.board;
                board.start(
                    child.seq,
                    &child.name,
                    &task,
                    cancellation.clone(),
                    Arc::clone(&steering),
                );
                if let Some(runs_on) = &child.runs_on {
                    board.set_runs_on(child.seq, runs_on);
                }
                self.tell_start(&child, &task);
                Ok(Job {
                    child,
                    tools,
                    limits,
                    cancellation,
                    steering,
                })
            }
            Err(error) => {
                // An earlier child is as it was, for another try.
                if request.resume.is_some() {
                    self.keep(child);
                }
                Err(error)
            }
        }
    }

    /// Tells the user that a child starts, where that is said in lines, and what
    /// it runs on when that is new to them.
    fn tell_start(&self, child: &Child, task: &str) {
        let runs_on = child.told_model();
        if self.bridge.board.announces() {
            let named = match runs_on {
                Some(runs_on) => format!("{} ({runs_on})", child.name),
                None => child.name.clone(),
            };
            self.parent.emit(Event::Notice {
                text: crate::agent_board::started_notice(&named, task),
            });
        } else if let Some(runs_on) = runs_on
            && self
                .bridge
                .told
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(runs_on.to_owned())
        {
            self.parent.emit(Event::Notice {
                text: format!(
                    "subagent {} runs on {runs_on}",
                    crate::agent_board::called(&child.name)
                ),
            });
        }
    }

    fn make_ready(
        &self,
        child: &mut Child,
        task: &str,
        admission: &Admission,
    ) -> Result<(Vec<ToolSpec>, BudgetSet)> {
        let mut limits = self.parent.limits();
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
        let tools = self.tools(admission, child.role.as_ref(), child.writes);
        let news = if child.writes {
            self.give_copy(child, &tools)?
        } else {
            String::new()
        };
        child.history.push_user(joined(task, "\n\n", &news));
        Ok((tools, limits))
    }

    /// Runs a child until its work ends, and nothing more.
    fn run(&self, job: Job) -> Ran {
        let Job {
            mut child,
            tools,
            limits,
            cancellation,
            steering,
        } = job;
        let bridge = self.bridge;
        let limit_inputs = bridge.limit_inputs.as_ref();
        let model = child
            .model
            .get_or_insert_with(|| self.parent.model())
            .clone();
        let (context_window, max_output) = match &child.elsewhere {
            Some(there) => (there.limits.context_window, there.limits.max_output),
            None => child_limits(self.parent, &model, limit_inputs),
        };
        let copy = child.copy.as_ref().filter(|_| child.writes);
        let instructions = match copy {
            Some(copy) => joined(&child.instructions, "\n\n", &copy.brief()),
            None => child.instructions.clone(),
        };
        let host = ChildHost {
            parent: self.parent,
            home: self.home,
            registry: self.registry,
            copy,
            tools,
            model,
            elsewhere: child.elsewhere.as_deref(),
            context_window,
            max_output,
            limit_inputs,
            cache_key: std::sync::OnceLock::new(),
            effort: child.effort,
            instructions,
            context: self.parent.context().also_cancelled_by(cancellation.flag()),
            steering,
            cancellation: cancellation.clone(),
            board: Some((&bridge.board, child.seq)),
            limits,
            images: Arc::clone(&child.images),
        };
        let finished = run_child_turn(&mut child.history, &host);
        let stopped =
            cancellation.is_cancelled_here() && !self.parent.cancellation().is_cancelled();
        let state = match &finished {
            Ok((_, None | Some(Stop::Steps))) => AgentState::Done,
            _ => AgentState::Failed,
        };
        let row = bridge.board.finish(child.seq, state);
        if bridge.board.announces()
            && let Some(row) = &row
        {
            self.parent.emit(Event::Notice {
                text: row.ended_notice(),
            });
        }
        Ran {
            child,
            finished,
            stopped,
        }
    }

    /// Brings a child's changes to the project, keeps the child to be continued
    /// and says what came of its task.
    fn settle(&self, ran: Ran) -> Result<ChildOutcome> {
        let Ran {
            mut child,
            finished,
            stopped,
        } = ran;
        // A limit or a failure ends a child in the middle of its work.
        let completed = !stopped && matches!(finished, Ok((_, None)));
        // One that was continued only to read leaves its unfinished work where
        // it is.
        let settled = if child.writes {
            self.settle_copy(&mut child, completed)
        } else {
            Settled::default()
        };
        let (seq, name) = (child.seq, child.name.clone());
        let runs_on = child.told_model().map(str::to_owned);
        self.release(child);
        // Stopping one child is the user's choice, not a failure of the work:
        // the parent hears that it was stopped, and its own turn goes on.
        if stopped {
            return Err(RuneError::new(
                ErrorCode::Cancelled,
                joined(&format!("the user stopped {name}"), ". ", &settled.note),
            ));
        }
        // An error of another provider would read as one of the agent's own.
        let whose = |why: &str| match &runs_on {
            Some(runs_on) => format!("{runs_on}: {why}"),
            None => why.to_owned(),
        };
        let (outcome, short) = finished.map_err(|error| {
            if settled.note.is_empty() && runs_on.is_none() {
                error
            } else {
                RuneError::new(
                    error.code(),
                    joined(&whose(error.message()), ". ", &settled.note),
                )
            }
        })?;
        let summary = match short {
            None => outcome.answer,
            Some(Stop::Steps) => partial_findings("at its step limit", &outcome.answer),
            Some(Stop::Early(why)) => {
                partial_findings(&format!("early: {}", whose(&why)), &work_so_far(&outcome))
            }
        };
        let id = rune_agent::ChildId {
            session: SessionId::generate(),
            seq,
        };
        Ok(ChildOutcome {
            id,
            label: labelled(seq, runs_on.as_deref()),
            // A role is reusable; it is not the name of a persistent child.
            name: None,
            summary: joined(&summary, "\n\n", &settled.note),
            changes: settled.changes,
            diff: settled.diff,
            failed: settled.failed,
        })
    }

    /// Notes that a child is no longer at work, and keeps it.
    fn release(&self, child: Child) {
        let seq = child.seq;
        self.bridge
            .known()
            .working
            .retain(|working| *working != seq);
        self.keep(child);
    }

    /// Keeps a child that can go on, forgetting the one kept longest when there
    /// are too many.
    fn keep(&self, child: Child) {
        if child.history.validate().is_err() {
            return;
        }
        let mut known = self.bridge.known();
        known.kept.push(child);
        if known.kept.len() > KEPT_CHILDREN {
            known.kept.remove(0);
        }
    }
}

impl Delegate for Runner<'_> {
    fn delegate(&self, request: &SubagentRequest, admission: &Admission) -> Result<ChildOutcome> {
        let job = self.prepare(request, admission)?;
        if !request.background {
            return self.settle(self.run(job));
        }
        let seq = job.child.seq;
        let label = labelled(seq, job.child.told_model());
        // The model hears the name that `continue` and the result go by.
        self.bridge.background.start(job)?;
        Ok(ChildOutcome {
            id: rune_agent::ChildId {
                session: SessionId::generate(),
                seq,
            },
            label,
            name: None,
            summary: "started in the background. Go on with other work; its result comes to you \
                      by itself, so do not wait for it or ask."
                .to_owned(),
            changes: None,
            diff: None,
            failed: false,
        })
    }
}

/// How the agent hears of a child: the name it goes by, and what it ran on when
/// that was chosen for it.
fn labelled(seq: u64, runs_on: Option<&str>) -> String {
    match runs_on {
        Some(runs_on) => format!("child-{seq} ({runs_on})"),
        None => format!("child-{seq}"),
    }
}

/// A text with a note after it, when there is one.
fn joined(text: &str, between: &str, note: &str) -> String {
    if note.is_empty() {
        text.to_owned()
    } else {
        format!("{}{between}{note}", text.trim_end())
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
    home: &'a dyn Home,
    registry: &'a Registry,
    /// Where it changes files; none for a child that only reads.
    copy: Option<&'a ChildCopy>,
    tools: Vec<ToolSpec>,
    model: String,
    /// The way to its model, when that is not its parent's way: everything of a
    /// request that depends on the provider then comes from here.
    elsewhere: Option<&'a Connection>,
    context_window: Option<u64>,
    max_output: Option<u64>,
    /// The settings the child's model is looked up in.
    limit_inputs: Option<&'a LimitInputs>,
    /// Its own prompt cache key, on a provider of its own.
    cache_key: std::sync::OnceLock<String>,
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
    images: Arc<crate::attachments::ToolImages>,
}

impl ChildHost<'_> {
    fn allowed(&self, name: &str) -> bool {
        self.tools.iter().any(|spec| spec.name == name)
            && self.parent.tools().iter().any(|spec| spec.name == name)
    }

    /// Marks this thread as acting for the child until dropped.
    fn acting(&self) -> Acting {
        Acting::enter(Actor {
            name: self
                .board
                .and_then(|(board, seq)| board.name(seq))
                .unwrap_or_default(),
            seq: self.seq(),
            context: self.copy.map(|_| self.context()),
            cancellation: self.cancellation.clone(),
        })
    }

    /// The settings that describe the provider it sends to.
    fn settings(&self) -> Option<(&rune_core::config::Settings, &rune_core::paths::Paths)> {
        let (settings, paths) = self.limit_inputs?;
        Some((
            self.elsewhere.map_or(settings, |there| &there.settings),
            paths,
        ))
    }

    /// The provider it sends to, when that is not its parent's.
    fn provider(&self) -> Option<&str> {
        self.elsewhere.map(|there| there.settings.provider.as_str())
    }

    /// The child's ordinal on the board.
    fn seq(&self) -> Option<u64> {
        self.board.map(|(_, seq)| seq)
    }

    /// Counts one request of the child, whatever it was for.
    fn count(&self, usage: &rune_net::stream::Usage) {
        self.parent
            .record_child_usage(self.provider(), &self.model, usage);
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
        late_work,
        host_refused,
        check_spending
    );

    fn dialect(&self) -> &dyn Provider {
        self.elsewhere
            .map_or_else(|| self.parent.dialect(), |there| there.dialect.as_ref())
    }
    fn endpoint(&self) -> std::borrow::Cow<'_, Endpoint> {
        self.elsewhere.map_or_else(
            || self.parent.endpoint(),
            |there| std::borrow::Cow::Borrowed(&there.endpoint),
        )
    }
    fn fetch(&self) -> Box<dyn rune_net::fetch::Fetch> {
        self.parent.fetch()
    }
    fn observe_response(&self, outcome: &rune_net::transport::StreamOutcome) {
        self.count(&outcome.usage);
    }
    fn request_cut(&self, usage: &rune_net::stream::Usage) {
        self.count(usage);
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
        self.parent
            .step_cost(provider.or(self.provider()), model, usage)
    }
    fn other_providers(&self) -> Vec<String> {
        match (self.elsewhere, self.settings()) {
            // Its parent's is always one of them.
            (Some(_), Some((settings, paths))) => {
                let others = crate::connections::elsewhere(settings, paths);
                others.into_iter().map(|other| other.provider).collect()
            }
            _ => self.parent.other_providers(),
        }
    }
    fn limit_wait(&self) -> Option<&rune_agent::limit::LimitWait> {
        self.parent.limit_wait()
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
        self.elsewhere.map_or_else(
            || self.parent.compaction_model(),
            |there| there.settings.compaction_model.clone(),
        )
    }
    fn compaction_window(&self) -> Option<u64> {
        if self.elsewhere.is_none() {
            return self.parent.compaction_window();
        }
        let (settings, paths) = self.settings()?;
        let model = self.compaction_model()?;
        crate::model_limits::resolve(settings, paths, &model, None).context_window
    }
    fn observed_overflow(&self, model: &str, tokens: u64) {
        match (self.elsewhere, self.settings()) {
            (Some(_), Some((settings, paths))) => crate::model_limits::record_observed(
                paths,
                &rune_core::config::provider_key(&settings.provider),
                model,
                tokens,
            ),
            _ => self.parent.observed_overflow(model, tokens),
        }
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
        let served = self.settings().and_then(|(settings, paths)| {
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
        self.elsewhere.map_or_else(
            || self.parent.provider_head_timeout_ms(),
            |there| crate::provider_setup::provider_head_timeout_ms(&there.settings),
        )
    }
    fn retry_policy(&self, max_attempts: usize) -> rune_agent::retry::RetryPolicy {
        self.parent.retry_policy(max_attempts)
    }
    fn stopped_by(&self) -> &'static str {
        self.parent.stopped_by()
    }
    fn concurrent_tool_host(&self, name: &str) -> Option<&(dyn Host + Sync)> {
        // The parent knows which of a child's tools read and may run together.
        (self.allowed(name) && self.parent.concurrent_tool_host(name).is_some()).then_some(self)
    }
    fn accepts_images(&self) -> bool {
        if let Some(there) = self.elsewhere {
            return there.dialect.capabilities().images
                && there
                    .vision
                    .or_else(|| {
                        let (settings, paths) = self.settings()?;
                        crate::provider_setup::cached_vision(settings, paths)
                    })
                    .unwrap_or(false);
        }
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
                    self.context().workspace(),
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
        self.elsewhere
            .map_or_else(|| self.parent.fast_mode(), |there| there.settings.fast_mode)
    }
    fn cache_key(&self) -> Option<String> {
        if self.elsewhere.is_none() {
            return self.parent.cache_key();
        }
        let key = self
            .cache_key
            .get_or_init(|| rune_net::provider::prefix_cache_key(&self.instructions, &self.tools));
        Some(key.clone())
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
        self.elsewhere.map_or_else(
            || self.parent.provider_order(),
            |there| there.settings.provider_order.clone(),
        )
    }
    fn provider_strict(&self) -> bool {
        self.elsewhere.map_or_else(
            || self.parent.provider_strict(),
            |there| there.settings.provider_strict,
        )
    }
    fn compat(
        &self,
        model: &str,
    ) -> (
        rune_net::compat::EndpointCompat,
        rune_net::compat::ModelTraits,
    ) {
        self.elsewhere.map_or_else(
            || self.parent.compat(model),
            |there| there.compat.resolve(model),
        )
    }
    // Child deltas and finish events belong to the child, not the parent's
    // transcript or recorder: they go to the child's own lines on the board,
    // and the parent displays and records the returned tool result.
    fn emit(&self, event: Event) {
        self.record(&event);
        // While a child waits for a limit, the run it belongs to does.
        if matches!(
            event,
            Event::LimitWait { .. } | Event::LimitWaitEnded { .. }
        ) {
            self.parent.emit(event);
        }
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
        if self.copy.is_some() {
            return self.decide_with_arguments(name, target, &serde_json::Value::Null);
        }
        let _acting = self.acting();
        self.parent.decide(name, target)
    }
    fn decide_with_arguments(
        &self,
        name: &str,
        target: Option<&str>,
        arguments: &serde_json::Value,
    ) -> (Outcome, String) {
        // A patch is decided as the edits it makes, whichever of them is offered.
        let patch = self.copy.is_some()
            && matches!(name, "write_file" | "edit_file")
            && self.allowed("apply_patch");
        if !self.allowed(name) && !patch {
            return self.decide(name, target);
        }
        let _acting = self.acting();
        let decide = |target: Option<&str>, arguments: &serde_json::Value| {
            self.parent.decide_with_arguments(name, target, arguments)
        };
        match self.copy {
            Some(copy) => copy.decide(self.parent, name, target, arguments, decide),
            None => decide(target, arguments),
        }
    }
    fn decide_quietly(&self, name: &str, target: Option<&str>) -> Outcome {
        let Some(copy) = self.copy else {
            return Outcome::Ask;
        };
        copy.decide(
            self.parent,
            name,
            target,
            &serde_json::Value::Null,
            |target, _| (self.parent.decide_quietly(name, target), String::new()),
        )
        .0
    }
    fn decide_outside_sandbox(
        &self,
        command: Option<&str>,
        arguments: &serde_json::Value,
    ) -> (Outcome, String) {
        let _acting = self.acting();
        self.parent.decide_outside_sandbox(command, arguments)
    }
    fn pre_tool_outcome(&self, call: &turn::PreparedCall) -> Result<turn::PreToolOutcome> {
        let _acting = self.acting();
        self.parent.pre_tool_outcome(call)
    }

    fn post_tool_effect(&self, result: &turn::CallResult) -> Option<turn::PostToolEffect> {
        let _acting = self.acting();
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
        match self.copy {
            Some(copy) => {
                let _acting = self.acting();
                rune_tools::hosts::run_asking(
                    context,
                    arguments,
                    |context| copy.run(self.home, self.registry, name, arguments, context),
                    |host| self.parent.host_refused(host, arguments),
                )
            }
            None => self.parent.execute_with_context(name, arguments, context),
        }
    }
    fn context(&self) -> ExecutionContext {
        let context = match self.copy {
            // Asked again each time, so a network the user allowed meanwhile
            // is there for the child's next command as for the parent's.
            Some(copy) => copy.context(self.parent.context(), self.cancellation.flag()),
            None => self.context.fork(),
        };
        let Some(there) = self.elsewhere else {
            return context;
        };
        // Its commands see neither the key it uses nor its parent's.
        let mut environment = (*context.environment).clone();
        let own = crate::provider_setup::command_environment(&there.settings);
        environment.withheld.extend_from_slice(&own.withheld);
        context.with_environment(Arc::new(environment))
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

    impl Home for Parent {}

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
            request_cut,
            late_work,
            host_refused,
            check_spending,
            step_cost,
            other_providers,
            limit_wait,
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

    /// A bridge that starts no child by itself.
    fn bridge() -> Arc<Bridge> {
        Bridge::new(read_authority(&parent()), None)
    }

    #[test]
    fn only_the_latest_children_are_kept_to_be_continued() {
        let (parent, registry, bridge) = (parent(), Registry::new(), bridge());
        let runner = Runner {
            parent: &parent,
            home: &parent,
            registry: &registry,
            bridge: &bridge,
        };
        let request = SubagentRequest::decode(&serde_json::json!({
            "action": "run", "task": "look",
        }))
        .expect("request");
        let admission = Admission::capture(&read_authority(&parent));
        for _ in 0..=KEPT_CHILDREN {
            let mut child = runner.new_child(&request, &admission).expect("child");
            child.history.push_user("look");
            runner.keep(child);
        }
        let gone = runner.earlier_child("child-1").err().expect("forgotten");
        assert!(gone.hint().is_some_and(|hint| hint.contains("child-9")));
        assert_eq!(runner.earlier_child("child-2").expect("kept").seq, 2);
        // Taken out while it works, and forgotten with the conversation.
        assert!(runner.earlier_child("child-2").is_err());
        bridge.forget();
        assert!(runner.earlier_child("child-9").is_err());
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
        let runner = Runner {
            parent: &parent,
            home: &parent,
            registry: &registry,
            bridge: &bridge(),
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
        let runner = Runner {
            parent: &parent,
            home: &parent,
            registry: &registry,
            bridge: &bridge(),
        };
        let names: Vec<String> = runner
            .tools(&Admission::capture(&authority), None, false)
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
            home: &parent,
            registry: &Registry::new(),
            copy: None,
            tools: parent.tools(),
            model: parent.model(),
            elsewhere: None,
            cache_key: std::sync::OnceLock::new(),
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
            images: Arc::default(),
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
            home: &parent,
            registry: &Registry::new(),
            copy: None,
            tools: parent.tools(),
            model: parent.model(),
            elsewhere: None,
            cache_key: std::sync::OnceLock::new(),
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
            images: Arc::default(),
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
        let runner = Runner {
            parent: &parent,
            home: &parent,
            registry: &registry,
            bridge: &bridge(),
        };
        *parent.tools.lock().expect("tools") = registry.all_schemas();
        let offered = runner.tools(&Admission::capture(&authority), None, false);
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
                .tools(&Admission::capture(&authority), None, false)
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
                .tools(&Admission::capture(&authority), None, false)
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
        let runner = Runner {
            parent: &parent,
            home: &parent,
            registry: &registry,
            bridge: &bridge(),
        };
        let admission = Admission::capture(&authority);
        let tools = runner.tools(&admission, Some(&role), false);
        assert_eq!(
            tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            ["read_file"]
        );
        let child = ChildHost {
            parent: &parent,
            home: &parent,
            registry: &Registry::new(),
            copy: None,
            tools,
            model: parent.model(),
            elsewhere: None,
            cache_key: std::sync::OnceLock::new(),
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
            images: Arc::default(),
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
        assert!(
            runner
                .tools(&admission, Some(&empty_role), false)
                .is_empty()
        );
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
            .call(
                &parent,
                &parent,
                &Registry::new(),
                &arguments,
                &parent.context,
            )
            .expect("tool failure");
        assert!(output.is_error);
        assert!(output.text.contains("child limit"), "{}", output.text);
        assert_eq!(bridge.children.load(Ordering::Relaxed), 0);
        parent.cancellation.cancel();
        let output = bridge
            .call(
                &parent,
                &parent,
                &Registry::new(),
                &arguments,
                &parent.context,
            )
            .expect("tool failure");
        assert!(output.is_error);
        assert!(output.text.contains("cancelled"), "{}", output.text);
        assert_eq!(bridge.children.load(Ordering::Relaxed), 0);
    }
}

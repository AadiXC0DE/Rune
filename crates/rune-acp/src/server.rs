//! The dispatch loop.
//!
//! One connection, one reader, one writer. Requests are answered on the reading
//! thread except for those that can take long, which have a thread of their own so
//! the connection stays live: a prompt turn, while the model streams, and what opens
//! or ends a session, while a server starts or another process holds it. That is what
//! lets a second prompt be admitted and queued instead of refused, and a stop be heard
//! whatever another session does.
//!
//! Two invariants hold the design together:
//!
//! - Standard output carries frames and nothing else. Every diagnostic goes to
//!   the configured log file, because a stray line on stdout is a malformed
//!   frame as far as the client is concerned.
//! - While protocol output is writable, a prompt that arrives during a turn is
//!   admitted. It is queued, or refused with a named reason once the queue is
//!   full. Output failure cancels the turn and discards its queue.

use std::collections::VecDeque;
use std::fmt;
use std::fs::OpenOptions;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use camino::{Utf8Path, Utf8PathBuf};
use rune_agent::earlier::Earlier;
use rune_agent::history::History;
use rune_agent::steering::{Cancellation, SteeringQueue};
use rune_agent::turn::{self, Event, Host, PLAN_MODE_NOTE, StopReason, run_turn};
use rune_context::mcp::Client;
use rune_core::budget::{BudgetSet, LimitName};
use rune_core::channel::RecvTimeoutError;
use rune_core::config::{Effort, Layer, PermissionMode};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::id::SessionId;
use rune_core::paths::Paths;
use rune_core::{SortedMap, SortedSet};
use rune_net::catalog::Catalog;
use rune_net::compat::{EndpointCompat, ModelTraits};
use rune_net::cost::Tally;
use rune_net::message::ToolSpec;
use rune_net::provider::{Provider, RequestPlan};
use rune_net::stream::Usage;
use rune_net::transport::Endpoint;
use rune_policy::decision::Outcome;
use rune_policy::rules::RuleSet;
use rune_session::event::SessionEvent;
use rune_session::usage::HelperKind;
use rune_tools::ask_user::AskUserQuestion;
use rune_tools::contract::{ExecutionContext, ToolOutput};
use rune_tools::hosts::{HostAnswer, Hosts};
use rune_tools::workspace::FileLimits;
use rune_tools::{Registry, Tool as _};
use serde_json::{Value, json};

use crate::extras::{
    Abilities, AskedCall, Extras, ModelChoice, QUESTION_TOOL, Record, SessionSetup, Settled,
    Submitted, TurnScope,
};
use crate::jsonrpc::{
    FrameError, Id, Message, Notification, REQUEST_CANCELLED, Request, Response, RpcError, Skim,
    Writer,
};
use crate::models::{ModelProfile, Models, RequestSettings};
use crate::prompt::{Prompt, SessionImages};
use crate::session::{
    At, Defaults, HostTool, LeftToPlan, Opening, SessionConfig, Sessions,
    available_commands_update, config_option_update, config_options, content_chunk,
    current_mode_update, kind_for_name, message_chunk, modes, notice, plan_update, split_model,
    text_block, title_update, tool_call, tool_call_update, tool_title, usage_update,
};

/// Protocol version this server speaks.
pub const PROTOCOL_VERSION: i64 = 1;

/// How long a blocking wait sleeps before rechecking cancellation.
///
/// A cancel has to take effect within an interactive pause.
const POLL: Duration = Duration::from_millis(25);

/// The same once a wait has lasted for [`LONG_WAIT`].
const SLOW_POLL: Duration = Duration::from_millis(250);

/// How long a wait looks for a cancellation that often.
const LONG_WAIT: Duration = Duration::from_secs(60);

/// Longest wait for the client to run one of its own tools.
const HOST_TOOL_TIMEOUT: Duration = Duration::from_secs(300);

/// How a request to the client ended.
enum ClientAnswer {
    /// The client answered with a result.
    Result(Value),
    /// The client answered with an error.
    Error(RpcError),
    /// No answer came within the wait.
    TimedOut,
    /// The turn was cancelled, or the connection went away, first.
    Cancelled,
}

/// Why a question to the user has no answer.
pub(crate) enum NoAnswer {
    /// The deadline the user configured has passed.
    TimedOut(u64),
    /// The turn was cancelled, or the client has no answer to give.
    None,
}

/// Time an in-flight turn is given to stop once input ends.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// Capacity discovery runs on the turn thread, within a short request budget.
const CONTEXT_LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

/// Which dialect an endpoint speaks.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Dialect {
    /// An OpenAI-compatible Chat Completions endpoint.
    #[default]
    ChatCompletions,
    /// An OpenAI Responses endpoint.
    Responses,
    /// An Anthropic Messages endpoint.
    Anthropic,
    /// A native Gemini Generate Content endpoint.
    Gemini,
    /// An OpenAI Responses endpoint paid by a ChatGPT plan.
    ChatGpt,
}

impl Dialect {
    /// Returns the dialect as a provider.
    #[must_use]
    pub fn provider(self) -> &'static dyn Provider {
        static CHAT: rune_net::chat_completions::ChatCompletions =
            rune_net::chat_completions::ChatCompletions;
        static RESPONSES: rune_net::responses::Responses = rune_net::responses::Responses;
        static ANTHROPIC: rune_net::anthropic::Anthropic = rune_net::anthropic::Anthropic;
        static GEMINI: rune_net::gemini::Gemini = rune_net::gemini::Gemini;
        match self {
            Self::ChatCompletions => &CHAT,
            Self::Responses => &RESPONSES,
            Self::Anthropic => &ANTHROPIC,
            Self::Gemini => &GEMINI,
            Self::ChatGpt => &rune_net::chatgpt::Plan,
        }
    }

    /// Returns the wire name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat_completions",
            Self::Responses => "responses",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
            Self::ChatGpt => rune_net::chatgpt::NAME,
        }
    }

    /// Parses the wire name. A plan has none: it takes a sign-in, which a
    /// program that names its dialect does not have.
    #[must_use]
    pub fn from_name(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "chat_completions" | "chat-completions" | "openai" => Some(Self::ChatCompletions),
            "responses" => Some(Self::Responses),
            "anthropic" | "messages" => Some(Self::Anthropic),
            "gemini" | "google" => Some(Self::Gemini),
            _ => None,
        }
    }
}

/// Builds workspace-specific instructions using the host's existing loader.
pub type InstructionLoader = fn(&Utf8Path, &Utf8Path, &BudgetSet) -> String;

/// Returns the rules in force for a permission mode.
///
/// A client can change a session's mode, and the shipped rules differ by mode,
/// so the server asks for them instead of holding one set.
pub type RuleSource = Arc<dyn Fn(PermissionMode) -> RuleSet + Send + Sync>;

/// Everything one server process needs.
pub struct ServerConfig {
    /// State layout, used to create and open sessions.
    pub paths: Paths,
    /// Default workspace when the client supplies no session cwd.
    pub workspace: Utf8PathBuf,
    /// Endpoint model requests go to.
    pub endpoint: Endpoint,
    /// Dialect the endpoint speaks.
    pub dialect: Dialect,
    /// Model used unless a session overrides it.
    pub model: String,
    /// The provider's name, when sessions can move between several.
    pub provider: Option<String>,
    /// Host instructions for every turn, independent of the session workspace.
    pub instructions: String,
    /// Optional loader for project instructions and skills at the session cwd.
    pub instruction_loader: Option<InstructionLoader>,
    /// Tool registry.
    pub registry: Registry,
    /// Rules in force before any session approval, for the session's mode.
    pub rules: RuleSource,
    /// Permission mode used unless a session overrides it.
    pub mode: PermissionMode,
    /// Whether a flag or a variable of this run gave it. A saved session then does not
    /// go on in a looser one.
    pub mode_chosen: bool,
    /// Reasoning effort requested.
    pub effort: Effort,
    /// Limits in force.
    pub limits: BudgetSet,
    /// Where diagnostics go. Standard output is never used for them.
    pub log_file: Option<Utf8PathBuf>,
    /// Context size of the default model when nothing states one.
    pub context_window: u64,
    /// What is known about each model. Without it, requests take the shape the
    /// dialect, the endpoint and the model's name call for.
    pub models: Option<Arc<dyn Models>>,
    /// Settings of every request.
    pub requests: RequestSettings,
    /// Directories every session may reach in addition to the workspace.
    pub additional_roots: Vec<Utf8PathBuf>,
    /// What shell commands receive beyond the minimal environment.
    pub environment: Arc<rune_tools::EnvironmentPolicy>,
    /// Whether sandboxed shell commands may use the network.
    pub network: bool,
    /// The hosts they may reach without it, when the user named some. A
    /// session with a configuration of its own has its own answers too.
    pub hosts: Option<Arc<Hosts>>,
    /// Whether shell commands may run where the host has no sandbox.
    pub allow_unsandboxed: bool,
    /// Tool cache directories sandboxed commands may write.
    pub cache_roots: Vec<Utf8PathBuf>,
    /// Builds the configuration of each session from its folder. Without it
    /// every session shares this one.
    pub session_setup: Option<SessionSetup>,
    /// Builds the same to read what a session there would start with. It starts
    /// nothing, and no session comes of it.
    pub session_preview: Option<SessionSetup>,
    /// What the program that embeds the server adds to the session this
    /// configuration is for.
    pub extras: Option<Arc<dyn Extras>>,
    /// Whether the command a client starts the server with signs in when
    /// [`LOGIN_FLAG`](crate::unconfigured::LOGIN_FLAG) is added to it.
    pub login: bool,
}

/// A configuration, with what was learned about its endpoint.
struct Setup {
    config: ServerConfig,
    /// Endpoint capacities, discovered when a turn first uses another model.
    model_catalog: OnceLock<Catalog>,
}

impl std::ops::Deref for Setup {
    type Target = ServerConfig;

    fn deref(&self) -> &ServerConfig {
        &self.config
    }
}

impl fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerConfig")
            .field("workspace", &self.workspace)
            .field("dialect", &self.dialect)
            .field("model", &self.model)
            .field("mode", &self.mode)
            .field("log_file", &self.log_file)
            .finish_non_exhaustive()
    }
}

impl ServerConfig {
    /// Builds a configuration with the built-in tool set.
    pub fn new(
        paths: Paths,
        workspace: Utf8PathBuf,
        endpoint: Endpoint,
        model: impl Into<String>,
    ) -> Result<Self> {
        let limits = BudgetSet::new();
        let mut registry = rune_tools::inventory::builtin(
            &FileLimits::from_budget(&limits),
            &limits,
            &Paths::from_process().managed_skills_dir(),
        )?;
        let model = model.into();
        rune_tools::inventory::tailor(
            &mut registry,
            &rune_tools::inventory::Tailoring {
                workspace: &workspace,
                interactive: true,
                edit_tool: rune_net::compat::edit_tool_for(&model),
            },
        );
        let context_window = Catalog::new("acp")
            .metadata_or_default(&model)
            .usable_context();
        let instructions =
            "You are Rune, a coding agent. Inspect and change files with the tools.".to_owned();
        Ok(Self {
            paths,
            workspace,
            endpoint,
            dialect: Dialect::default(),
            model,
            provider: None,
            instructions,
            instruction_loader: None,
            registry,
            rules: Arc::new(|_| RuleSet::new()),
            mode: PermissionMode::default(),
            mode_chosen: false,
            effort: Effort::default(),
            limits,
            log_file: None,
            context_window,
            models: None,
            requests: RequestSettings::default(),
            additional_roots: Vec::new(),
            environment: Arc::default(),
            network: false,
            hosts: None,
            // The configured default: Windows has no command sandbox yet.
            allow_unsandboxed: cfg!(windows),
            cache_roots: Vec::new(),
            session_setup: None,
            session_preview: None,
            extras: None,
            login: false,
        })
    }

    /// Sets the dialect.
    #[must_use]
    pub const fn with_dialect(mut self, dialect: Dialect) -> Self {
        self.dialect = dialect;
        self
    }

    /// Sets the tool registry.
    #[must_use]
    pub fn with_registry(mut self, registry: Registry) -> Self {
        self.registry = registry;
        self
    }

    /// Sets the permission rules, the same in every mode.
    #[must_use]
    pub fn with_rules(mut self, rules: RuleSet) -> Self {
        self.rules = Arc::new(move |_| rules.clone());
        self
    }

    /// Sets the permission mode, the loosest a saved session then goes on in.
    #[must_use]
    pub const fn with_mode(mut self, mode: PermissionMode) -> Self {
        self.mode = mode;
        self.mode_chosen = true;
        self
    }

    /// Sets the reasoning effort.
    #[must_use]
    pub const fn with_effort(mut self, effort: Effort) -> Self {
        self.effort = effort;
        self
    }

    /// Sets the system instructions.
    #[must_use]
    pub fn with_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = instructions.into();
        self
    }

    /// Sets the loader used to discover instructions at each session's cwd.
    #[must_use]
    pub const fn with_instruction_loader(mut self, loader: InstructionLoader) -> Self {
        self.instruction_loader = Some(loader);
        self
    }

    /// Sets the limits and rebuilds the tool set from them.
    pub fn with_limits(mut self, limits: BudgetSet) -> Result<Self> {
        self.registry = rune_tools::inventory::builtin(
            &FileLimits::from_budget(&limits),
            &limits,
            &Paths::from_process().managed_skills_dir(),
        )?;
        rune_tools::inventory::tailor(
            &mut self.registry,
            &rune_tools::inventory::Tailoring {
                workspace: &self.workspace,
                interactive: true,
                edit_tool: rune_net::compat::edit_tool_for(&self.model),
            },
        );
        self.limits = limits;
        Ok(self)
    }

    /// Sends diagnostics to a file instead of standard error.
    #[must_use]
    pub fn with_log_file(mut self, path: Option<Utf8PathBuf>) -> Self {
        self.log_file = path;
        self
    }

    /// Sets the default model's context size reported in usage updates.
    #[must_use]
    pub const fn with_context_window(mut self, tokens: u64) -> Self {
        self.context_window = tokens;
        self
    }
}

/// A prompt waiting for its session's turn to settle.
struct Queued {
    id: Id,
    session: String,
    prompt: Prompt,
}

/// The turns running, by session. One without an entry is idle.
type Turns = SortedMap<String, Active>;

/// The requests that open or end a session. They can wait for a server that starts,
/// for another process or for a snapshot. So can naming one that is not open here.
const LIFECYCLE: [&str; 7] = [
    "session/new",
    "session/load",
    "session/resume",
    "session/close",
    "session/delete",
    "session/set_title",
    "_rune/session/fork",
];

/// The sessions being opened or ended, each on a thread of its own.
#[derive(Default)]
struct Changing {
    /// How many there are, a new session included, which has no name yet.
    count: usize,
    /// What the client sent for each of them meanwhile. It is carried out afterwards,
    /// in the order it came in.
    held: SortedMap<String, VecDeque<Message>>,
}

/// The session a message is for, when it names one.
fn session_of(message: &Message) -> Option<&str> {
    let params = match message {
        Message::Request(request) => &request.params,
        Message::Notification(notification) => &notification.params,
        Message::Response(_) => return None,
    };
    params.get("sessionId")?.as_str()
}

/// The state of the one turn a session may be running.
#[derive(Default)]
struct Active {
    /// Absent once the turn is over.
    cancellation: Option<Cancellation>,
    /// The request the turn answers.
    request: Option<Id>,
    /// Cancels the tools the running turn invoked. Registered once the turn has
    /// taken its execution context, which is the point at which a tool may exist.
    tools: Option<rune_tools::contract::Cancellation>,
    /// The running turn's steering queue, registered with its tool handle.
    steering: Option<Arc<SteeringQueue>>,
    /// Prompts admitted while the turn runs, in arrival order.
    queue: VecDeque<Queued>,
}

impl Active {
    fn starting() -> Self {
        Self {
            cancellation: Some(Cancellation::new()),
            ..Self::default()
        }
    }

    /// Whether the turn runs, rather than having its answer written.
    const fn is_running(&self) -> bool {
        self.cancellation.is_some()
    }

    fn cancel(&self) {
        if let Some(cancellation) = &self.cancellation {
            cancellation.cancel();
        }
        if let Some(tools) = &self.tools {
            tools.cancel();
        }
    }
}

/// A server serving one connection.
///
/// Shared between the reading thread and the turn thread, so it is always held
/// in an [`Arc`].
pub struct Server<W: Write + Send + 'static> {
    /// What the server was started with, for the connection itself and for a
    /// session that has no setup of its own.
    config: Arc<Setup>,
    /// The setups built for open sessions, by session.
    setups: Mutex<SortedMap<String, Arc<Setup>>>,
    writer: Mutex<Writer<W>>,
    /// A failed frame makes this connection unusable for any further work.
    output_failed: AtomicBool,
    /// What the client can show, once an initialize request was answered.
    client: OnceLock<Abilities>,
    sessions: Mutex<Sessions>,
    /// Requests this server issued, by identifier, awaiting a client answer.
    pending: Mutex<SortedMap<i64, rune_core::channel::Sender<Response>>>,
    next_request: AtomicI64,
    log: Mutex<Option<std::fs::File>>,
    active: Mutex<Turns>,
    settled: Condvar,
    /// The sessions being opened or ended.
    changing: Mutex<Changing>,
    /// The client is gone: what is opened from now on is ended again.
    ended: AtomicBool,
    /// Cap on prompts admitted while a turn runs.
    queue_depth: usize,
}

impl<W: Write + Send + 'static> fmt::Debug for Server<W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Server")
            .field("model", &self.config.model)
            .finish_non_exhaustive()
    }
}

impl<W: Write + Send + 'static> Server<W> {
    /// Builds a server that writes frames to `output`.
    pub fn new(config: ServerConfig, output: W) -> Result<Self> {
        let log = match &config.log_file {
            Some(path) => Some(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(PathBuf::from(path.as_str()))?,
            ),
            None => None,
        };
        let queue_depth = config
            .limits
            .get_usize(LimitName::SteeringQueueDepth)
            .max(1);
        let mut defaults = SessionConfig::new(config.model.clone(), config.effort, config.mode);
        defaults.mode_chosen = config.mode_chosen;
        let sessions = Sessions::new(
            config.paths.clone(),
            config.workspace.clone(),
            defaults,
            &config.limits,
            config.additional_roots.clone(),
        );
        Ok(Self {
            config: Arc::new(Setup::new(config)),
            setups: Mutex::default(),
            writer: Mutex::new(Writer::new(output)),
            output_failed: AtomicBool::new(false),
            client: OnceLock::new(),
            sessions: Mutex::new(sessions),
            pending: Mutex::new(SortedMap::new()),
            next_request: AtomicI64::new(1),
            log: Mutex::new(log),
            active: Mutex::default(),
            settled: Condvar::new(),
            changing: Mutex::default(),
            ended: AtomicBool::new(false),
            queue_depth,
        })
    }

    /// Serves messages while the input and protocol output remain usable.
    ///
    /// A frame the reader could not accept is answered with an error and the
    /// connection carries on. Only a failure of the stream itself ends the loop.
    /// Output failure cancels turn work immediately; a blocked input read still
    /// waits for input or EOF before this method returns.
    pub fn run<R: BufRead>(self: &Arc<Self>, input: R) -> Result<()> {
        let mut reader = crate::jsonrpc::Reader::new(input);
        loop {
            if self.output_failed.load(Ordering::SeqCst) {
                break;
            }
            match reader.read_message() {
                Ok(None) => break,
                Ok(Some(message)) => self.dispatch(message),
                Err(err) if err.is_fatal() => {
                    self.shutdown();
                    return Err(err.to_rune_error());
                }
                Err(err) => self.reject(reader.take_rejected(), &err),
            }
        }
        self.shutdown();
        Ok(())
    }

    /// Goes on with a connection that was answered before a provider was there: with
    /// what its client said of itself, and its request that has no answer yet.
    pub fn take_over(self: &Arc<Self>, handshake: &Value, request: Request) {
        let _ = self.client.set(Abilities::of(handshake));
        self.dispatch(Message::Request(request));
    }

    /// Reports a frame the reader could not accept to whoever waits for it: the
    /// client, under the identifier of its request, or the turn that asked the client
    /// for something.
    fn reject(&self, frame: Skim, err: &FrameError) {
        self.note(format_args!("rejected a frame: {err}"));
        let mut error = err.to_rpc_error();
        if let Some(Id::Number(id)) = &frame.id
            && !frame.calls
            && self
                .pending
                .lock()
                .is_ok_and(|pending| pending.contains_key(id))
        {
            error.message = format!("its answer cannot be read: {}", error.message);
            self.resolve(Response::failed(frame.id, error));
            return;
        }
        self.fail(frame.id, error);
    }

    /// Writes one frame.
    fn send(&self, message: &Message) {
        let outcome = match self.writer.lock() {
            Ok(mut writer) => {
                if self.output_failed.load(Ordering::SeqCst) {
                    return;
                }
                let outcome = writer.write_message(message);
                if outcome.is_err() {
                    self.output_failed.store(true, Ordering::SeqCst);
                }
                outcome
            }
            Err(_) => return,
        };
        if let Err(err) = outcome {
            // This can run on the turn thread. Signal cancellation without
            // waiting for that same thread to settle, or holding the writer.
            if let Ok(mut turns) = self.active.lock() {
                for active in turns.values_mut() {
                    active.queue.clear();
                    active.cancel();
                }
            }
            if let Ok(mut pending) = self.pending.lock() {
                pending.clear();
            }
            self.note(format_args!("could not write a frame: {err}"));
        }
    }

    /// Writes a diagnostic line.
    ///
    /// Never to standard output: a line there is a frame as far as the client is
    /// concerned, and a malformed frame costs the connection.
    fn note(&self, message: fmt::Arguments<'_>) {
        let Ok(mut guard) = self.log.lock() else {
            return;
        };
        match guard.as_mut() {
            Some(file) => {
                let _ = writeln!(file, "{message}");
            }
            None => {
                let _ = writeln!(std::io::stderr(), "{message}");
            }
        }
    }

    /// Answers a request.
    fn respond(&self, id: Id, result: Value) {
        self.send(&Message::Response(Response::ok(id, result)));
    }

    /// Reports a failure for a request.
    fn fail(&self, id: Option<Id>, error: RpcError) {
        self.send(&Message::Response(Response::failed(id, error)));
    }

    /// Routes a client's answer to the request that asked for it.
    fn resolve(&self, response: Response) {
        let Some(Id::Number(id)) = response.id.clone() else {
            self.note(format_args!(
                "ignoring a response for an identifier this server did not issue"
            ));
            return;
        };
        let sender = self
            .pending
            .lock()
            .ok()
            .and_then(|mut guard| guard.remove(&id));
        match sender {
            Some(sender) => {
                // A receiver that went away is a turn that already stopped,
                // which is normal rather than a fault.
                let _ = sender.send(response);
            }
            None => self.note(format_args!("ignoring a response for unknown request {id}")),
        }
    }

    /// Puts something to the person at the client and waits for the answer.
    ///
    /// People answer after lunch, or from a phone, so this waits as long as the
    /// turn and the connection live, unless the user set a deadline.
    pub(crate) fn ask(
        &self,
        method: &str,
        params: Value,
        cancellation: &Cancellation,
    ) -> std::result::Result<Value, NoAnswer> {
        let limit = self
            .config
            .limits
            .get(LimitName::AcpPermissionTimeoutMs)
            .value();
        let timeout = limit.map(Duration::from_millis);
        match self.call_client(method, params, cancellation, timeout) {
            ClientAnswer::Result(answer) => Ok(answer),
            ClientAnswer::TimedOut => Err(NoAnswer::TimedOut(limit.unwrap_or_default())),
            ClientAnswer::Error(_) | ClientAnswer::Cancelled => Err(NoAnswer::None),
        }
    }

    /// Routes one incoming message.
    fn dispatch(self: &Arc<Self>, message: Message) {
        if self.output_failed.load(Ordering::SeqCst) {
            return;
        }
        let session = session_of(&message).map(str::to_owned);
        let slow = matches!(&message, Message::Request(request)
            if LIFECYCLE.contains(&request.method.as_str()));
        {
            let mut changing = self.lock_changing();
            if let Some(session) = &session
                && let Some(held) = changing.held.get_mut(session)
            {
                held.push_back(message);
                return;
            }
            if slow {
                changing.count = changing.count.saturating_add(1);
                if let Some(session) = &session {
                    changing.held.insert(session.clone(), VecDeque::new());
                }
            }
        }
        if slow {
            let server = Arc::clone(self);
            std::thread::spawn(move || {
                server.carry_out(message);
                server.changed(session.as_deref());
            });
        } else {
            self.carry_out(message);
        }
    }

    fn lock_changing(&self) -> std::sync::MutexGuard<'_, Changing> {
        self.changing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Goes on with what the client sent for a session while it was opened or ended.
    fn changed(self: &Arc<Self>, session: Option<&str>) {
        while let Some(session) = session {
            let next = {
                let mut changing = self.lock_changing();
                let next = changing.held.get_mut(session).and_then(VecDeque::pop_front);
                if next.is_none() {
                    changing.held.remove(session);
                }
                next
            };
            match next {
                None => break,
                Some(Message::Request(request)) if self.ended.load(Ordering::SeqCst) => {
                    self.fail(Some(request.id), RpcError::internal("the connection ended"));
                }
                Some(message) => self.carry_out(message),
            }
        }
        if self.ended.load(Ordering::SeqCst) {
            self.end_setups();
        }
        let mut changing = self.lock_changing();
        changing.count = changing.count.saturating_sub(1);
    }

    /// Does what one message asks for.
    fn carry_out(self: &Arc<Self>, message: Message) {
        match message {
            Message::Response(response) => self.resolve(response),
            Message::Notification(notification) => {
                if let Err(error) = self.handle(&notification.method, &notification.params, None) {
                    self.note(format_args!(
                        "notification `{}` failed: {}",
                        notification.method, error.message
                    ));
                }
            }
            Message::Request(request) => self.call(request),
        }
    }

    /// Handles a request, answering it exactly once.
    fn call(self: &Arc<Self>, request: Request) {
        let id = request.id;
        match self.handle(&request.method, &request.params, Some(id.clone())) {
            Ok(Some(result)) => {
                // The commands are announced once the client knows the session
                // they belong to, which for a new session is its response.
                let opened = match request.method.as_str() {
                    "session/new" | "_rune/session/fork" => result.get("sessionId"),
                    "session/load" | "session/resume" => request.params.get("sessionId"),
                    _ => None,
                }
                .and_then(Value::as_str)
                .map(str::to_owned);
                self.respond(id, result);
                if let Some(session) = opened {
                    self.announce_commands(&session);
                    self.say_notices(&session);
                }
            }
            // A queued prompt answers itself once it runs.
            Ok(None) => {}
            Err(error) => self.fail(Some(id), error),
        }
    }

    /// Routes a method to its handler.
    ///
    /// Returns `None` only when the method took ownership of its response.
    fn handle(
        self: &Arc<Self>,
        method: &str,
        params: &Value,
        id: Option<Id>,
    ) -> std::result::Result<Option<Value>, RpcError> {
        match method {
            "initialize" => {
                if id.is_none() {
                    return Err(RpcError::invalid_request("initialize must be a request"));
                }
                self.initialize(params).map(Some)
            }
            "session/new"
            | "session/load"
            | "session/resume"
            | "session/close"
            | "session/delete"
            | "session/list"
            | "session/options"
            | "session/set_config_option"
            | "session/set_mode"
            | "session/set_title"
            | "session/cancel"
            | "session/prompt"
            | "_rune/session/steer"
            | "_rune/session/state"
            | "_rune/session/fork"
                if self.client.get().is_none() =>
            {
                Err(
                    RpcError::invalid_request("send initialize before calling session methods")
                        .with_data(json!({
                            "code": "not_initialized",
                            "protocolVersion": PROTOCOL_VERSION,
                        })),
                )
            }
            // Whoever gets here has a provider.
            "authenticate" => Ok(Some(json!({}))),
            "session/new" => self.new_session(params).map(Some),
            "session/load" => self.open_stored(params, true).map(Some),
            "session/resume" => self.open_stored(params, false).map(Some),
            "session/close" => self.close_session(params).map(Some),
            "session/delete" => self.delete_session(params).map(Some),
            "session/list" => self.list_sessions(params).map(Some),
            "session/options" => self.session_options(params).map(Some),
            "session/set_config_option" => self.set_config_option(params).map(Some),
            "session/set_mode" => self.set_mode(params).map(Some),
            "session/set_title" => self.set_title(params).map(Some),
            "$/cancel_request" => self.withdraw(params).map(Some),
            "session/cancel" => self.cancel(params).map(Some),
            "session/prompt" => self.prompt(params, id),
            "_rune/session/steer" => self.steer(params).map(Some),
            "_rune/session/state" => self.session_report(params).map(Some),
            "_rune/session/fork" => self.fork_session(params).map(Some),
            other => Err(RpcError::method_not_found(other)),
        }
    }

    /// Answers `initialize` with the version this server speaks.
    ///
    /// A client names the latest version it knows. The answer to one we do not
    /// speak is the latest we do, and with it the connection speaks ours: a client
    /// that cannot closes it, and any other goes on without a second handshake.
    fn initialize(&self, params: &Value) -> std::result::Result<Value, RpcError> {
        if self.client.get().is_some() {
            return Err(
                RpcError::invalid_request("connection is already initialized")
                    .with_data(json!({"code": "already_initialized"})),
            );
        }
        if params
            .get("protocolVersion")
            .and_then(Value::as_u64)
            .is_none()
        {
            return Err(
                RpcError::invalid_params("protocolVersion must be a nonnegative integer")
                    .with_data(json!({"code": "invalid_field", "field": "protocolVersion"})),
            );
        }
        let _ = self.client.set(Abilities::of(params));
        let client = params
            .get("clientInfo")
            .and_then(|info| info.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        // On standard error it would be the last line of a server that ends without a
        // word, and read as the reason.
        if self.config.log_file.is_some() {
            self.note(format_args!("client `{client}` opened a connection"));
        }
        let images = self.config.dialect.provider().capabilities().images;
        let methods = if self.config.login {
            crate::unconfigured::login_methods(params)
        } else {
            json!([])
        };
        Ok(welcome(images, &methods))
    }

    /// Answers `session/new`.
    fn new_session(self: &Arc<Self>, params: &Value) -> std::result::Result<Value, RpcError> {
        let roots = additional_roots(params)?;
        let chosen = initial_options(params)?;
        let workspace = optional_string(params, "cwd")?
            .map_or_else(|| self.config.workspace.clone(), Utf8PathBuf::from);
        require_folder(&workspace, "cwd")?;
        let mcp = crate::mcp::connect(params, &self.config.limits, &workspace)?;
        let setup = self.setup_in(&workspace, None)?;
        let host_tools = host_tools(&setup, params, mcp.as_deref())?;
        let mut sessions = self.lock_sessions()?;
        let id = sessions
            .create_from(&setup.defaults(), workspace, roots)
            .map_err(|err| RpcError::from_rune(&err))?;
        sessions
            .set_mcp(&id, mcp)
            .map_err(|err| RpcError::from_rune(&err))?;
        sessions
            .set_host_tools(&id, host_tools)
            .map_err(|err| RpcError::from_rune(&err))?;
        drop(sessions);
        self.keep_setup(&id, &setup, false);
        // It moves to another provider only when nothing else holds it.
        drop(setup);
        self.start_with(&id, &chosen);
        let mut opened = self.session_state(&id)?;
        opened["sessionId"] = id.into();
        Ok(opened)
    }

    /// Sets what the client chose for a session as it is opened. What cannot be set is
    /// left as it is: the client sees what became of it in the answer.
    fn start_with(&self, id: &str, chosen: &[(String, String)]) {
        for (option, value) in chosen {
            if let Err(err) = self.choose(id, option, value) {
                self.note(format_args!(
                    "session `{id}` starts without {option} `{value}`: {}",
                    err.message
                ));
            }
        }
    }

    /// Answers `session/options`: what a session in this folder would start with, or
    /// what a saved one would go on with. Nothing is opened or started for it.
    fn session_options(&self, params: &Value) -> std::result::Result<Value, RpcError> {
        additional_roots(params)?;
        let workspace = Utf8PathBuf::from(string_field(params, "cwd")?);
        require_folder(&workspace, "cwd")?;
        let id = optional_string(params, "sessionId")?;
        if let Some(id) = &id
            && self.lock_sessions()?.get(id).is_ok()
        {
            return self.session_state(id);
        }
        let provider = match &id {
            Some(id) => {
                self.lock_sessions()?
                    .stored(id)
                    .map_err(|err| RpcError::from_rune(&err))?
                    .1
            }
            None => None,
        };
        let setup = match &self.config.session_preview {
            Some(build) => build(&workspace, provider.as_deref(), self.abilities())
                .map(|config| Arc::new(Setup::new(config)))
                .map_err(|err| RpcError::from_rune(&err))?,
            None => Arc::clone(&self.config),
        };
        let defaults = setup.defaults();
        let config = match &id {
            Some(id) => self
                .lock_sessions()?
                .would_start_with(&defaults, id)
                .map_err(|err| RpcError::from_rune(&err))?,
            None => defaults.config,
        };
        Ok(json!({
            "modes": modes(&config),
            "configOptions": setup.options(&config),
        }))
    }

    /// Answers `session/load`, which replays the stored conversation first, and
    /// `session/resume`, which replays nothing.
    fn open_stored(
        self: &Arc<Self>,
        params: &Value,
        replay: bool,
    ) -> std::result::Result<Value, RpcError> {
        let id = string_field(params, "sessionId")?;
        let roots = additional_roots(params)?;
        let chosen = initial_options(params)?;
        let named = optional_string(params, "cwd")?.map(Utf8PathBuf::from);
        if let Some(named) = &named {
            require_folder(named, "cwd")?;
        }
        let (recorded, provider) = self
            .lock_sessions()?
            .stored(&id)
            .map_err(|err| RpcError::from_rune(&err))?;
        let folder = named.as_ref().or(recorded.as_ref());
        if named.is_none()
            && let Some(recorded) = &recorded
        {
            require_folder(recorded, "cwd")?;
        }
        let workspace = folder.unwrap_or(&self.config.workspace);
        let mcp = crate::mcp::connect(params, &self.config.limits, workspace)?;
        let setup = self.stored_setup(&id, workspace, provider.as_deref())?;
        let host_tools = host_tools(&setup, params, mcp.as_deref())?;
        self.end_setup_elsewhere(&id, &setup)?;
        // Another process may be about to let go of it, which is waited for, and not
        // with the sessions locked. One that is open here is taken over below.
        let dir = {
            let sessions = self.lock_sessions()?;
            match sessions.get(&id) {
                Ok(_) => None,
                Err(_) => Some(
                    sessions
                        .dir_of(&id)
                        .map_err(|err| RpcError::from_rune(&err))?,
                ),
            }
        };
        let log = dir
            .map(|dir| rune_session::store::SessionStore::open_and_read(&dir))
            .transpose()
            .map_err(|err| RpcError::from_rune(&err))?;
        let updates = {
            let mut sessions = self.lock_sessions()?;
            let defaults = setup.defaults();
            let opening = Opening {
                roots,
                folder: folder.map(|folder| &**folder),
                log,
            };
            let opened = if replay {
                sessions.load_from(&defaults, &id, opening)
            } else {
                sessions.open(&defaults, &id, opening).map(|()| Vec::new())
            };
            let updates = opened.map_err(|err| RpcError::from_rune(&err))?;
            Self::count_before(&sessions, &setup, &id);
            sessions
                .set_mcp(&id, mcp)
                .map_err(|err| RpcError::from_rune(&err))?;
            sessions
                .set_host_tools(&id, host_tools)
                .map_err(|err| RpcError::from_rune(&err))?;
            updates
        };
        self.keep_setup(&id, &setup, true);
        drop(setup);
        for update in updates {
            self.send(&Message::Notification(update));
        }
        self.start_with(&id, &chosen);
        self.session_state(&id)
    }

    /// Counts what a stored session had cost before it was opened here, and what those
    /// it was branched from had.
    fn count_before(sessions: &Sessions, setup: &Setup, id: &str) {
        if let Some(models) = &setup.models
            && let Ok(session) = sessions.get(id)
            && let Ok(mut spent) = session.spent.lock()
            && spent.cost() == rune_net::cost::Cost::default()
        {
            *spent = models.spent_before(&session.counted);
        }
    }

    /// Builds the setup of a session in `workspace`, before anything is locked:
    /// it reads files and may start servers.
    fn setup_in(
        &self,
        workspace: &Utf8Path,
        provider: Option<&str>,
    ) -> std::result::Result<Arc<Setup>, RpcError> {
        match &self.config.session_setup {
            Some(build) => build(workspace, provider, self.abilities())
                .map(|config| Arc::new(Setup::new(config)))
                .map_err(|err| RpcError::from_rune(&err)),
            None => Ok(Arc::clone(&self.config)),
        }
    }

    /// The setup of a stored session that is about to be opened in `workspace`: the
    /// one it has, when it is open there already, so what it left running stays its
    /// own.
    fn stored_setup(
        &self,
        id: &str,
        workspace: &Utf8Path,
        provider: Option<&str>,
    ) -> std::result::Result<Arc<Setup>, RpcError> {
        if !self.is_busy(id) {
            self.come_back(id);
        }
        let open = self
            .setups
            .lock()
            .map_or(None, |setups| setups.get(id).cloned());
        match open {
            Some(setup) if crate::session::same_folder(&setup.workspace, workspace) => Ok(setup),
            _ => self.setup_in(workspace, provider),
        }
    }

    /// Ends the setup an open session has, when it is about to go on with another
    /// one, for another folder. Before that is recorded, since a snapshot of the old
    /// folder is still written.
    fn end_setup_elsewhere(
        &self,
        id: &str,
        next: &Arc<Setup>,
    ) -> std::result::Result<(), RpcError> {
        let is_other = |setups: &SortedMap<String, Arc<Setup>>| {
            setups.get(id).is_some_and(|held| !Arc::ptr_eq(held, next))
        };
        if !self.setups.lock().is_ok_and(|setups| is_other(&setups)) {
            return Ok(());
        }
        if self.is_busy(id) {
            return Err(RpcError::invalid_request(format!(
                "session `{id}` has a turn running; open it in another folder once it ends"
            ))
            .with_data(json!({"code": "turn_running"})));
        }
        let held = self
            .setups
            .lock()
            .map_or(None, |mut setups| setups.remove(id));
        if let Some(held) = held {
            Self::end_setup(id, &held);
        }
        Ok(())
    }

    /// Returns what a session runs with.
    fn setup(&self, id: &str) -> Arc<Setup> {
        self.setups
            .lock()
            .map_or(None, |setups| setups.get(id).cloned())
            .unwrap_or_else(|| Arc::clone(&self.config))
    }

    /// Keeps the setup of a session that is open now, unless it is the
    /// connection's own. `resumed` says that the session has a past.
    fn keep_setup(self: &Arc<Self>, id: &str, setup: &Arc<Setup>, resumed: bool) {
        if Arc::ptr_eq(setup, &self.config) {
            return;
        }
        let before = self.setups.lock().map_or(None, |mut setups| {
            setups.insert(id.to_owned(), Arc::clone(setup))
        });
        // Opened again without having been closed, it goes on as it was.
        if before.is_none()
            && let Some(extras) = &setup.extras
        {
            // Weak, because the server holds the session's parts.
            let (server, session) = (Arc::downgrade(self), id.to_owned());
            let record: Record = Arc::new(move |event| {
                let server = server
                    .upgrade()
                    .ok_or_else(|| RuneError::new(ErrorCode::Cancelled, "the connection ended"))?;
                let mut sessions = server.sessions.lock().map_err(|_| {
                    RuneError::new(ErrorCode::Internal, "the session state is unavailable")
                })?;
                sessions.record(&session, event).map(|_| ())
            });
            extras.opened(id, resumed, record);
        }
    }

    /// Ends what a session's setup keeps running.
    fn end_setup(id: &str, setup: &Setup) {
        setup.registry.shutdown();
        if let Some(extras) = &setup.extras {
            extras.closed(id);
        }
    }

    /// Issues a request to the client and waits up to `timeout` for its answer,
    /// keeping an error answer rather than discarding it. A request given up is
    /// withdrawn, so the client does not go on showing it.
    fn call_client(
        &self,
        method: &str,
        params: Value,
        cancellation: &Cancellation,
        timeout: Option<Duration>,
    ) -> ClientAnswer {
        let started = Instant::now();
        let id = self.next_request.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = rune_core::channel::unbounded();
        if let Ok(mut guard) = self.pending.lock() {
            guard.insert(id, sender);
        }
        self.send(&Message::Request(Request::new(
            Id::Number(id),
            method,
            params,
        )));
        let answer = loop {
            if cancellation.is_cancelled() {
                break ClientAnswer::Cancelled;
            }
            // Somebody who has not answered within a minute may take hours.
            let poll = if started.elapsed() < LONG_WAIT {
                POLL
            } else {
                SLOW_POLL
            };
            let remaining = timeout.map_or(poll, |limit| limit.saturating_sub(started.elapsed()));
            if remaining.is_zero() {
                break ClientAnswer::TimedOut;
            }
            match receiver.recv_timeout(poll.min(remaining)) {
                Ok(response) => {
                    break match response.into_outcome() {
                        Some(Ok(value)) => ClientAnswer::Result(value),
                        Some(Err(error)) => ClientAnswer::Error(error),
                        None => ClientAnswer::Error(RpcError::internal(
                            "the client answered with neither a result nor an error",
                        )),
                    };
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break ClientAnswer::Cancelled,
            }
        };
        if let Ok(mut guard) = self.pending.lock() {
            guard.remove(&id);
        }
        if matches!(answer, ClientAnswer::TimedOut | ClientAnswer::Cancelled) {
            self.send(&Message::Notification(Notification::new(
                "$/cancel_request",
                json!({ "requestId": id }),
            )));
        }
        answer
    }

    /// Renders the modes and configuration options of an open session.
    fn session_state(&self, id: &str) -> std::result::Result<Value, RpcError> {
        let setup = self.setup(id);
        let sessions = self.lock_sessions()?;
        let session = sessions.get(id).map_err(|err| RpcError::from_rune(&err))?;
        Ok(json!({
            "modes": modes(session.config()),
            "configOptions": setup.options(session.config()),
        }))
    }

    /// Answers `session/close`.
    fn close_session(&self, params: &Value) -> std::result::Result<Value, RpcError> {
        let id = string_field(params, "sessionId")?;
        self.cancel_session(&id);
        let setup = self
            .setups
            .lock()
            .map_or(None, |mut setups| setups.remove(&id));
        if let Some(setup) = setup {
            // Nothing a closed session started keeps running. Its log is still
            // open here, for what is left to write.
            Self::end_setup(&id, &setup);
        }
        let mut sessions = self.lock_sessions()?;
        // One that is closed already is as the client wants it.
        if let Err(err) = sessions.close(&id)
            && sessions.dir_of(&id).is_err()
        {
            return Err(RpcError::from_rune(&err));
        }
        Ok(json!({}))
    }

    /// Answers `session/set_title`, for an open session as for a stored one.
    fn set_title(&self, params: &Value) -> std::result::Result<Value, RpcError> {
        let id = string_field(params, "sessionId")?;
        let title = string_field(params, "title")?;
        let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
        let title: String = title.chars().take(MAX_TITLE_CHARS).collect();
        if title.is_empty() {
            return Err(RpcError::from_rune(&RuneError::invalid_field(
                "title",
                "must not be empty",
            )));
        }
        let event = SessionEvent::TitleSet {
            title: title.clone(),
        };
        let dir = {
            let mut sessions = self.lock_sessions()?;
            if sessions.get(&id).is_ok() {
                sessions.record(&id, event.clone()).map(|_| None)
            } else {
                sessions.dir_of(&id).map(Some)
            }
        }
        .map_err(|err| RpcError::from_rune(&err))?;
        if let Some(dir) = dir {
            rune_session::store::SessionStore::open(&dir)
                .and_then(|store| store.append(event))
                .map_err(|err| RpcError::from_rune(&err))?;
        }
        Ok(json!({ "title": title }))
    }

    /// Answers `session/delete`, for an open session as for a stored one. A client
    /// that opens a session only to read the models removes it this way.
    fn delete_session(&self, params: &Value) -> std::result::Result<Value, RpcError> {
        let id = string_field(params, "sessionId")?;
        let key = id
            .parse::<SessionId>()
            .map_err(|err| RpcError::from_rune(&err))?;
        self.stop_turns(Some(&id));
        // Its log is written until the turn has ended.
        let ended = self.active.lock().is_ok_and(|turns| {
            self.settled
                .wait_timeout_while(turns, SHUTDOWN_GRACE, |turns| turns.contains_key(&id))
                .is_ok_and(|(turns, _)| !turns.contains_key(&id))
        });
        if !ended {
            return Err(RpcError::invalid_request(format!(
                "session `{id}` has a turn that does not stop"
            ))
            .with_data(json!({"code": "turn_running"})));
        }
        if self.lock_sessions()?.get(&id).is_ok() {
            self.close_session(params)?;
        }
        rune_session::store::delete(&self.config.paths, &key)
            .map_err(|err| RpcError::from_rune(&err))?;
        Ok(json!({}))
    }

    /// Answers `session/list`, for the folder it names or for all of them.
    fn list_sessions(&self, params: &Value) -> std::result::Result<Value, RpcError> {
        let workspace = optional_string(params, "cwd")?.map(Utf8PathBuf::from);
        if let Some(workspace) = &workspace {
            require_absolute(workspace, "cwd")?;
        }
        // Where the page before ended, as it said itself.
        let skip = match optional_string(params, "cursor")? {
            None => 0,
            Some(cursor) => cursor.parse::<usize>().map_err(|_| {
                RpcError::from_rune(&RuneError::invalid_field(
                    "cursor",
                    "`cursor` is none that this server gave; list again without one",
                ))
            })?,
        };
        let (found, more) = self.lock_sessions()?.list_in(workspace.as_deref(), skip);
        let listed: Vec<Value> = found
            .into_iter()
            .map(|summary| {
                json!({
                    "sessionId": summary.id,
                    "cwd": rune_core::paths::display_path(&summary.cwd),
                    "title": summary.title,
                    "updatedAt": summary.updated_at,
                })
            })
            .collect();
        let mut answer = json!({ "sessions": listed });
        if let Some(more) = more {
            answer["nextCursor"] = more.to_string().into();
        }
        Ok(answer)
    }

    /// Answers `session/set_config_option`, returning the resulting options.
    fn set_config_option(&self, params: &Value) -> std::result::Result<Value, RpcError> {
        let id = string_field(params, "sessionId")?;
        let option = string_field(params, "configId")?;
        let options = self.choose(&id, &option, &string_field(params, "value")?)?;
        match option.as_str() {
            "mode" => self.announce_mode(&id),
            // Another provider may have something to say.
            "model" => self.say_notices(&id),
            _ => {}
        }
        Ok(json!({ "configOptions": options }))
    }

    /// Sets an option of a session and returns all of them. Tells the client nothing.
    fn choose(&self, id: &str, option: &str, value: &str) -> std::result::Result<Value, RpcError> {
        if option == "mode" {
            return self.change_mode(id, value);
        }
        let setup = self.setup(id);
        let mut value = value;
        if option == "model" {
            let choices = setup.choices();
            let (mut provider, mut model) = split_model(value, &choices);
            // Of a provider without a list of models, or one that is not connected. As
            // the name of a model it would go to the provider in use, with its key.
            if provider.is_none()
                && setup.extras.is_some()
                && let (Some(named), rest) = rune_core::config::split_model(value)
                && (setup.provider.as_deref() == Some(named) || is_provider(named))
            {
                (provider, model) = (Some(named), rest);
            }
            // The earlier model can still read all of a conversation that is too
            // long for the next one.
            self.lock_sessions()?
                .leave_model(id, |config, images| setup.earlier(config, images));
            if let Some(provider) = provider.filter(|name| setup.provider.as_deref() != Some(name))
            {
                drop(setup);
                self.move_session(id, provider, model)?;
                return Ok(self.session_state(id)?["configOptions"].take());
            }
            value = model;
        }
        let mut sessions = self.lock_sessions()?;
        sessions
            .set_config_option(id, option, value)
            .map_err(|err| RpcError::from_rune(&err))?;
        let session = sessions.get(id).map_err(|err| RpcError::from_rune(&err))?;
        Ok(setup.options(session.config()))
    }

    /// Puts a session on a model of another provider. The conversation, its log
    /// and what the session holds stay.
    fn move_session(
        &self,
        id: &str,
        provider: &str,
        model: &str,
    ) -> std::result::Result<(), RpcError> {
        if self.is_busy(id) {
            return Err(still_running(id));
        }
        self.move_now(id, provider, model, true)
    }

    /// [`Self::move_session`] while nothing of the session runs. `chosen` says
    /// that the user chose the model.
    fn move_now(
        &self,
        id: &str,
        provider: &str,
        model: &str,
        chosen: bool,
    ) -> std::result::Result<(), RpcError> {
        {
            let mut setups = self
                .setups
                .lock()
                .map_err(|_| RpcError::internal("the session state is unavailable"))?;
            let slot = setups
                .get_mut(id)
                .ok_or_else(|| RpcError::from_rune(&crate::session::unknown_session(id)))?;
            // Nothing else holds it between two turns.
            let setup = Arc::get_mut(slot).ok_or_else(|| still_running(id))?;
            let Some(extras) = setup.config.extras.clone() else {
                return Err(RpcError::internal("the session has no other provider"));
            };
            let next = extras
                .move_to(provider, model, &mut setup.config)
                .map_err(|err| RpcError::from_rune(&err))?;
            *slot = Arc::new(Setup::new(next));
        }
        self.lock_sessions()?
            .move_model(id, provider, model, chosen)
            .map_err(|err| RpcError::from_rune(&err))
    }

    /// Puts a session on the model its mode asks for, before its next turn: the
    /// one set for plan mode while it plans, the one it was on afterwards. Not
    /// when the mode changes, so a client that steps through the modes costs
    /// nothing. What cannot be done is told, and the turn goes on where it is.
    fn follow_mode(&self, id: &str) {
        let setup = self.setup(id);
        let (planning, here, left) = {
            let Ok(mut sessions) = self.sessions.lock() else {
                return;
            };
            let Ok(session) = sessions.get(id) else {
                return;
            };
            let planning = session.config().planning;
            let here = (setup.provider.clone(), session.config().model.clone());
            let Ok(slot) = sessions.left_to_plan(id) else {
                return;
            };
            if planning == slot.is_some() {
                return;
            }
            (planning, here, slot.take())
        };
        let refused = if planning {
            let Some(wanted) = setup
                .extras
                .as_ref()
                .and_then(|extras| extras.plan_model(&here.1))
            else {
                return;
            };
            // Nothing may hold it while the session moves.
            drop(setup);
            let went = wanted.and_then(|(provider, model)| {
                let there = (provider.or_else(|| here.0.clone()), model);
                self.lend(id, &here, &there).map(|()| there)
            });
            let (planned_on, refused) = match went {
                Ok(there) => (Some(there), None),
                Err(why) => (None, Some(why)),
            };
            let on = here.1.clone();
            if let Ok(mut sessions) = self.sessions.lock()
                && let Ok(slot) = sessions.left_to_plan(id)
            {
                *slot = Some(LeftToPlan {
                    back: here,
                    planned_on,
                });
            }
            refused.map(|why| format!("plan_model cannot be used: {why}; planning on {on}"))
        } else {
            let Some(left) = left.filter(|left| left.planned_on.as_ref() == Some(&here)) else {
                return;
            };
            drop(setup);
            self.lend(id, &here, &left.back).err().map(|why| {
                format!(
                    "cannot go back to {}: {why}; staying on {}",
                    left.back.1, here.1
                )
            })
        };
        if let Some(line) = refused {
            self.tell(id, "agent_message_chunk", &line);
        } else if let Ok(state) = self.session_state(id) {
            self.send(&Message::Notification(config_option_update(
                id,
                &state["configOptions"],
            )));
        }
    }

    /// Puts a session that plans back on the model it left, before it is opened anew
    /// or copied. What comes of that plans as well, and its next prompt goes to the
    /// model of plan mode again.
    fn come_back(&self, id: &str) {
        let setup = self.setup(id);
        let left = {
            let Ok(mut sessions) = self.sessions.lock() else {
                return;
            };
            let Ok(session) = sessions.get(id) else {
                return;
            };
            let here = (setup.provider.clone(), session.config().model.clone());
            let Ok(slot) = sessions.left_to_plan(id) else {
                return;
            };
            if slot
                .as_ref()
                .is_none_or(|left| left.planned_on.as_ref() != Some(&here))
            {
                return;
            }
            slot.take().map(|left| (here, left))
        };
        drop(setup);
        if let Some((here, left)) = left
            && self.lend(id, &here, &left.back).is_err()
            && let Ok(mut sessions) = self.sessions.lock()
            && let Ok(slot) = sessions.left_to_plan(id)
        {
            *slot = Some(left);
        }
    }

    /// Moves a session from `here` to `there` without making it the model the
    /// user chose.
    fn lend(&self, id: &str, here: &At, there: &At) -> std::result::Result<(), String> {
        if here == there {
            return Ok(());
        }
        // A request that is being answered holds the setup for a moment.
        for _ in 0..LEND_TRIES {
            if self.setups.lock().is_ok_and(|setups| {
                setups
                    .get(id)
                    .is_none_or(|held| Arc::strong_count(held) == 1)
            }) {
                break;
            }
            std::thread::sleep(LEND_PAUSE);
        }
        let unavailable = || "the session state is unavailable".to_owned();
        {
            let setup = self.setup(id);
            self.sessions
                .lock()
                .map_err(|_| unavailable())?
                .leave_model(id, |config, images| setup.earlier(config, images));
        }
        match &there.0 {
            Some(provider) if here.0.as_ref() != Some(provider) => self
                .move_now(id, provider, &there.1, false)
                .map_err(|err| err.message),
            _ => self
                .sessions
                .lock()
                .map_err(|_| unavailable())?
                .lend_model(id, &there.1)
                .map_err(|err| err.message().to_owned()),
        }
    }

    /// Answers `session/set_mode`. A client that shows the options is told that one
    /// of them changed.
    fn set_mode(&self, params: &Value) -> std::result::Result<Value, RpcError> {
        let id = string_field(params, "sessionId")?;
        let options = self.change_mode(&id, &string_field(params, "modeId")?)?;
        self.announce_mode(&id);
        self.send(&Message::Notification(config_option_update(&id, &options)));
        Ok(json!({}))
    }

    /// Changes a session's mode and returns the options with it.
    fn change_mode(&self, id: &str, mode: &str) -> std::result::Result<Value, RpcError> {
        let setup = self.setup(id);
        let mut sessions = self.lock_sessions()?;
        sessions
            .set_mode(id, mode)
            .map_err(|err| RpcError::from_rune(&err))?;
        let session = sessions.get(id).map_err(|err| RpcError::from_rune(&err))?;
        Ok(setup.options(session.config()))
    }

    /// Tells the client the mode a session is in now.
    fn announce_mode(&self, id: &str) {
        let update = self.lock_sessions().ok().and_then(|sessions| {
            let session = sessions.get(id).ok()?;
            Some(current_mode_update(id, session.config()))
        });
        if let Some(update) = update {
            self.send(&Message::Notification(update));
        }
    }

    /// Returns the custom commands a session's prompts can start with.
    ///
    /// Read again for each use rather than kept, so a command file added
    /// during a session is offered on the next listing.
    fn custom_commands(&self, workspace: &Utf8Path) -> Vec<rune_context::commands::Command> {
        rune_context::commands::discover(workspace, &self.config.paths.config_root)
            .map(|discovery| discovery.commands)
            .unwrap_or_default()
    }

    /// Sends the commands a session's prompts can start with.
    fn announce_commands(&self, session: &str) {
        let workspace = match self.lock_sessions() {
            Ok(sessions) => match sessions.get(session) {
                Ok(entry) => entry.workspace().to_owned(),
                Err(_) => return,
            },
            Err(_) => return,
        };
        let commands = self.custom_commands(&workspace);
        let own = self
            .setup(session)
            .extras
            .as_ref()
            .map(|extras| extras.commands())
            .unwrap_or_default();
        self.send(&Message::Notification(available_commands_update(
            session, &own, &commands,
        )));
    }

    /// Shows the client that a prompt was taken up, block by block as it sent them.
    fn show_prompt(&self, session: &str, blocks: &[Value]) {
        for block in blocks {
            self.send(&Message::Notification(content_chunk(
                session,
                "user_message_chunk",
                block,
            )));
        }
    }

    /// Tells the user what the session's setup has to say.
    fn say_notices(&self, session: &str) {
        let mut notices = self
            .lock_sessions()
            .map(|mut sessions| sessions.take_notices(session))
            .unwrap_or_default();
        if let Some(extras) = &self.setup(session).extras {
            notices.extend(extras.notices());
        }
        for notice in notices {
            self.note(format_args!("warning: {notice}"));
            self.tell(session, "agent_message_chunk", &notice);
        }
    }

    /// What the client said it can show.
    fn abilities(&self) -> Abilities {
        self.client.get().copied().unwrap_or_default()
    }

    /// Tells the user something that is no part of the answer: as a notice where
    /// the client knows them, else among the chunks of this kind.
    fn tell(&self, session: &str, kind: &str, text: &str) {
        self.send(&Message::Notification(if self.abilities().notices {
            notice(session, text)
        } else {
            message_chunk(session, kind, &format!("{text}\n\n"))
        }));
    }

    /// Stops the active turn.
    fn cancel(&self, params: &Value) -> std::result::Result<Value, RpcError> {
        let id = string_field(params, "sessionId")?;
        self.cancel_session(&id);
        Ok(json!({}))
    }

    /// Takes back a prompt the client withdraws: one that runs is stopped, as by
    /// `session/cancel`, and one that waits is answered without having run. Any other
    /// request is carried out as it is.
    fn withdraw(&self, params: &Value) -> std::result::Result<Value, RpcError> {
        let wanted = params
            .get("requestId")
            .and_then(Id::from_value)
            .ok_or_else(|| RpcError::from_rune(&RuneError::missing_field("requestId")))?;
        let mut waiting = None;
        // Behind a session that is being opened.
        for held in self.lock_changing().held.values_mut() {
            let is_wanted = |message: &Message| {
                matches!(message, Message::Request(request)
                    if request.id == wanted && request.method == "session/prompt")
            };
            if let Some(at) = held.iter().position(is_wanted) {
                held.remove(at);
                waiting = Some(wanted.clone());
            }
        }
        if let Ok(mut turns) = self.active.lock() {
            for active in turns.values_mut() {
                if active.request.as_ref() == Some(&wanted) {
                    active.cancel();
                }
                if let Some(at) = active.queue.iter().position(|queued| queued.id == wanted) {
                    active.queue.remove(at);
                    waiting = Some(wanted.clone());
                }
            }
        }
        if waiting.is_some() {
            let said = "the prompt was withdrawn before it ran";
            self.fail(waiting, RpcError::new(REQUEST_CANCELLED, said));
        }
        Ok(json!({}))
    }

    /// Answers `_rune/session/steer`: the text reaches the running turn at its
    /// next model boundary, where `session/prompt` would wait for the turn to
    /// end. With no turn running for the session it is refused, so a client
    /// knows to send a prompt instead.
    fn steer(&self, params: &Value) -> std::result::Result<Value, RpcError> {
        let id = string_field(params, "sessionId")?;
        let text = string_field(params, "text")?;
        if text.trim().is_empty() {
            return Err(RpcError::invalid_params("text must not be empty")
                .with_data(json!({"code": "invalid_field", "field": "text"})));
        }
        let steering = {
            let turns = self
                .active
                .lock()
                .map_err(|_| RpcError::internal("the turn state is unavailable"))?;
            turns.get(&id).and_then(|active| active.steering.clone())
        };
        let Some(steering) = steering else {
            return Err(RpcError::invalid_request(format!(
                "no turn is running in session `{id}`; send session/prompt instead"
            ))
            .with_data(json!({"code": "no_turn"})));
        };
        steering
            .submit(text)
            .map_err(|err| RpcError::from_rune(&err))?;
        Ok(json!({}))
    }

    /// Answers `_rune/session/state` with what a client shows about a session.
    fn session_report(&self, params: &Value) -> std::result::Result<Value, RpcError> {
        let id = string_field(params, "sessionId")?;
        let running = self
            .active
            .lock()
            .is_ok_and(|turns| turns.get(&id).is_some_and(Active::is_running));
        let sessions = self.lock_sessions()?;
        let session = sessions.get(&id).map_err(|err| RpcError::from_rune(&err))?;
        let config = session.config();
        Ok(json!({
            "sessionId": id,
            "cwd": rune_core::paths::display_path(session.workspace().as_str()),
            "model": config.model,
            "mode": config.mode_id(),
            "running": running,
            "messages": session.message_count(),
            "usage": session.usage_report(),
        }))
    }

    /// Answers `_rune/session/fork`: a new session that starts from a copy of
    /// this one's conversation, which the original keeps unchanged.
    fn fork_session(self: &Arc<Self>, params: &Value) -> std::result::Result<Value, RpcError> {
        let id = string_field(params, "sessionId")?;
        if self.is_busy(&id) {
            return Err(RpcError::invalid_request(format!(
                "session `{id}` has a turn running; fork it once the turn ends"
            ))
            .with_data(json!({"code": "turn_running"})));
        }
        self.come_back(&id);
        let (workspace, provider) = {
            let sessions = self.lock_sessions()?;
            let session = sessions.get(&id).map_err(|err| RpcError::from_rune(&err))?;
            (
                session.workspace().to_owned(),
                session.config().provider.clone(),
            )
        };
        let setup = self.setup_in(&workspace, provider.as_deref())?;
        let mut sessions = self.lock_sessions()?;
        let forked = sessions
            .fork_from(&setup.defaults(), &id)
            .map_err(|err| RpcError::from_rune(&err))?;
        Self::count_before(&sessions, &setup, &forked);
        let session = sessions
            .get(&forked)
            .map_err(|err| RpcError::from_rune(&err))?;
        let opened = json!({
            "sessionId": forked,
            "modes": modes(session.config()),
            "configOptions": setup.options(session.config()),
        });
        drop(sessions);
        self.keep_setup(&forked, &setup, true);
        Ok(opened)
    }

    /// Requests cancellation for the active turn of one session.
    fn cancel_session(&self, id: &str) {
        if let Ok(turns) = self.active.lock()
            && let Some(active) = turns.get(id)
        {
            active.cancel();
        }
    }

    /// Stops the turn of one session, or of every one, for good: the prompts that wait
    /// behind it are answered without having run.
    fn stop_turns(&self, only: Option<&str>) {
        let mut waiting = Vec::new();
        if let Ok(mut turns) = self.active.lock() {
            for (session, active) in turns.iter_mut() {
                if only.is_none_or(|only| only == session) {
                    active.cancel();
                    waiting.extend(active.queue.drain(..));
                }
            }
        }
        for queued in waiting {
            let cancelled = json!({ "stopReason": "cancelled" });
            self.send(&Message::Response(Response::ok(queued.id, cancelled)));
        }
    }

    /// Whether a session has a turn running or prompts waiting for one.
    ///
    /// A client may act on a turn's answer before the thread that wrote it has let
    /// go of the session, which is a moment later, so that moment is waited for.
    fn is_busy(&self, id: &str) -> bool {
        let answering = |turns: &mut Turns| {
            turns
                .get(id)
                .is_some_and(|active| !active.is_running() && active.queue.is_empty())
        };
        let Ok(turns) = self.active.lock() else {
            return true;
        };
        self.settled
            .wait_timeout_while(turns, SHUTDOWN_GRACE, answering)
            .map_or(true, |(turns, _)| turns.contains_key(id))
    }

    /// Admits a prompt.
    ///
    /// The turn runs on its own thread so the reading thread stays free, and so
    /// that the sessions of one connection do not wait for each other. A prompt
    /// arriving while its own session has a turn running is queued and answered
    /// once that turn settles, which is what keeps a client from losing a message
    /// typed while the agent was working.
    fn prompt(
        self: &Arc<Self>,
        params: &Value,
        id: Option<Id>,
    ) -> std::result::Result<Option<Value>, RpcError> {
        let Some(id) = id else {
            return Err(RpcError::invalid_params(
                "`session/prompt` needs an identifier so its result has somewhere to go",
            ));
        };
        let session = string_field(params, "sessionId")?;
        let prompt = Prompt::parse(params, self.setup(&session).dialect.provider())?;
        rune_core::secrets::refuse_as_prompt(&prompt.text)
            .map_err(|err| RpcError::from_rune(&err))?;
        {
            let sessions = self.lock_sessions()?;
            sessions
                .get(&session)
                .map_err(|err| RpcError::from_rune(&err))?;
        }

        let arriving = Queued {
            id,
            session,
            prompt,
        };
        let running = {
            let Ok(mut turns) = self.active.lock() else {
                return Err(RpcError::internal("the session state is unavailable"));
            };
            if self.output_failed.load(Ordering::SeqCst) {
                return Err(RpcError::internal("the protocol output is unavailable"));
            }
            if let Some(active) = turns.get_mut(&arriving.session) {
                {
                    if active.queue.len() >= self.queue_depth {
                        let error = RuneError::new(
                            ErrorCode::LimitExceeded,
                            format!(
                                "{} prompts are already queued for the running turn, the limit is {}",
                                active.queue.len(),
                                self.queue_depth
                            ),
                        )
                        .with_hint("wait for the running turn to settle");
                        self.note(format_args!("refused a queued prompt: {}", error.message()));
                        return Err(RpcError::from_rune(&error));
                    }
                    self.note(format_args!(
                        "queued a prompt for `{}` behind the running turn",
                        arriving.session
                    ));
                    active.queue.push_back(arriving);
                    None
                }
            } else {
                let active = Active {
                    request: Some(arriving.id.clone()),
                    ..Active::starting()
                };
                turns.insert(arriving.session.clone(), active);
                Some(arriving)
            }
        };
        if let Some(arriving) = running {
            let server = Arc::clone(self);
            std::thread::spawn(move || run_queued(&server, arriving));
        }
        Ok(None)
    }

    /// Locks the session map, reporting a poisoned lock as an internal fault.
    fn lock_sessions(&self) -> std::result::Result<std::sync::MutexGuard<'_, Sessions>, RpcError> {
        self.sessions
            .lock()
            .map_err(|_| RpcError::internal("the session state is unavailable"))
    }

    /// Stops every running turn and waits briefly for them to finish reporting.
    fn shutdown(&self) {
        self.ended.store(true, Ordering::SeqCst);
        self.stop_turns(None);
        let Ok(mut turns) = self.active.lock() else {
            return;
        };
        let deadline = Instant::now().checked_add(SHUTDOWN_GRACE);
        let expired = |at: Option<Instant>| at.is_none_or(|deadline| Instant::now() >= deadline);
        while !turns.is_empty() && !expired(deadline) {
            match self.settled.wait_timeout(turns, POLL) {
                Ok((guard, _)) => turns = guard,
                Err(_) => return,
            }
        }
        drop(turns);
        // One that takes longer ends what it opened by itself.
        while self.lock_changing().count > 0 && !expired(deadline) {
            std::thread::sleep(POLL);
        }
        self.end_setups();
    }

    /// Ends what every open session keeps running.
    fn end_setups(&self) {
        let setups = self
            .setups
            .lock()
            .map(|mut setups| std::mem::take(&mut *setups))
            .unwrap_or_default();
        for (id, setup) in setups {
            Self::end_setup(&id, &setup);
        }
    }
}

/// What the server says of itself in answer to `initialize`.
pub(crate) fn welcome(images: bool, auth_methods: &Value) -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "agentCapabilities": {
            "loadSession": true,
            "promptCapabilities": {
                "image": images,
                "audio": false,
                "embeddedContext": true,
            },
            "mcpCapabilities": { "http": true, "sse": true },
            "sessionCapabilities": {
                "additionalDirectories": {},
                "close": {},
                "delete": {},
                "list": {},
                "options": {},
                "resume": {},
                "title": {},
            },
        },
        "agentInfo": {
            "name": "rune",
            "version": env!("CARGO_PKG_VERSION"),
            "title": "Rune",
        },
        "authMethods": auth_methods,
        // Extensions beyond ACP, named under the leading underscore the
        // protocol reserves for them.
        "_meta": {
            "rune": {
                "tools": true,
                "toolCallMethod": crate::host_tools::CALL_METHOD,
                "steer": true,
                "state": true,
                "fork": true,
            },
        },
    })
}

/// Runs one turn, then every prompt that was queued behind it.
///
/// The queue drains here rather than on the reading thread, so the order the
/// prompts arrived in is the order they run and the order they are answered in.
fn run_queued<W: Write + Send + 'static>(server: &Arc<Server<W>>, first: Queued) {
    let session = first.session.clone();
    let mut next = Some(first);
    while let Some(queued) = next.take() {
        let answer = run_one(server, queued);
        // The turn's state is settled before its answer goes out, so a client
        // that asks about the session as soon as the answer arrives finds the
        // turn over rather than still running. The entry that stays holds back
        // new prompts and shutdown until the answer is written; the writer can
        // take the state lock itself, so the answer is not sent under it.
        if let Ok(mut turns) = server.active.lock()
            && let Some(active) = turns.get_mut(&session)
        {
            active.cancellation = None;
            active.tools = None;
            active.steering = None;
        }
        server.send(&answer);
        next = {
            let Ok(mut turns) = server.active.lock() else {
                return;
            };
            let following = turns.get_mut(&session).and_then(|active| {
                if server.output_failed.load(Ordering::SeqCst) {
                    active.queue.clear();
                }
                active.queue.pop_front().inspect(|next| {
                    active.cancellation = Some(Cancellation::new());
                    active.request = Some(next.id.clone());
                })
            });
            if following.is_none() {
                turns.remove(&session);
            }
            following
        };
        if next.is_none() {
            server.settled.notify_all();
        }
    }
}

/// Longest name a client can give a session.
const MAX_TITLE_CHARS: usize = 200;

/// How often, and how long apart, a session's setup is looked at until nothing else
/// holds it: half a second together.
const LEND_TRIES: u32 = 50;
const LEND_PAUSE: Duration = Duration::from_millis(10);

/// Whether a name is that of a provider or of an account at one, connected or not.
fn is_provider(name: &str) -> bool {
    rune_net::providers::lookup(name).is_some() || rune_core::config::is_account(name)
}

/// The refusal to change what a running turn stands on.
fn still_running(id: &str) -> RpcError {
    RpcError::invalid_request(format!(
        "session `{id}` has a turn running; choose a model of another provider once it ends"
    ))
    .with_data(json!({"code": "turn_running"}))
}

/// Runs one accepted prompt as a turn and returns the answer to its request,
/// for the caller to send once the turn's state is settled.
fn run_one<W: Write + Send + 'static>(server: &Arc<Server<W>>, mut queued: Queued) -> Message {
    let session = queued.session.clone();
    server.follow_mode(&session);
    let setup = server.setup(&session);
    let snapshot = match server.sessions.lock() {
        Ok(sessions) => sessions.snapshot(&session),
        Err(_) => Err(RuneError::new(
            ErrorCode::Internal,
            "the session state is unavailable",
        )),
    };
    let snapshot = match snapshot {
        Ok(snapshot) => snapshot,
        Err(err) => {
            return Message::Response(Response::failed(Some(queued.id), RpcError::from_rune(&err)));
        }
    };

    queued.prompt.mask_attached(snapshot.context.workspace());
    let own = queued
        .prompt
        .typed
        .strip_prefix('/')
        .and_then(|text| setup.extras.as_ref()?.command(text));
    if let Some(answer) = own {
        server.show_prompt(&session, &queued.prompt.shown);
        server.send(&Message::Notification(message_chunk(
            &session,
            "agent_message_chunk",
            &answer,
        )));
        return Message::Response(Response::ok(queued.id, json!({ "stopReason": "end_turn" })));
    }

    // A custom command is recorded as its expansion, which is what the model
    // reads, so a loaded session continues from the same conversation.
    let (expanded, typed) = expand_command(server, snapshot.context.workspace(), &queued.prompt);
    let shown = std::mem::take(&mut queued.prompt.shown);
    let cancellation = {
        // The tool handle is registered here, because this is the point a tool
        // can first be running.
        let tools = snapshot.context.cancellation();
        server
            .active
            .lock()
            .map(|mut turns| {
                let active = turns.entry(session.clone()).or_default();
                // Output can fail before the turn registers its tool handle.
                if server.output_failed.load(Ordering::SeqCst) {
                    tools.cancel();
                    if let Some(cancellation) = &active.cancellation {
                        cancellation.cancel();
                    }
                }
                active.tools = Some(tools);
                active.steering = Some(Arc::clone(&snapshot.steering));
                active.cancellation.clone().unwrap_or_default()
            })
            .unwrap_or_default()
    };

    let mut tools = match &setup.extras {
        Some(extras) => extras.tools(),
        None => rune_tools::inventory::advertisement(&setup.registry),
    };
    if let Some(client) = &snapshot.mcp {
        let given = client.tools();
        // A server the client gave this session goes before a configured one
        // of the same name.
        tools.retain(|tool| !given.iter().any(|given| given.name == tool.name));
        tools.extend(given.into_iter().map(|tool| ToolSpec {
            name: tool.name,
            description: tool.description,
            input_schema: tool.input_schema,
        }));
    }
    tools.extend(snapshot.host_tools.iter().map(|tool| ToolSpec {
        name: tool.name.clone(),
        description: tool.description.clone(),
        input_schema: tool.input_schema.clone(),
    }));
    let mut history = snapshot.history;
    let host = TurnHost {
        server: Arc::clone(server),
        images: Arc::clone(&snapshot.images),
        dialect: WithImages {
            dialect: setup.dialect.provider(),
            images: Arc::clone(&snapshot.images),
        },
        session: session.clone(),
        context_window: AtomicU64::new(setup.context_window(&snapshot.config.model)),
        profile: setup.profile(&snapshot.config.model),
        cache_key: snapshot.cache_key,
        earlier: snapshot.earlier,
        config: snapshot.config.clone(),
        rules: snapshot.rules,
        context: snapshot
            .context
            .clone()
            .with_offline(setup.endpoint.offline)
            .with_environment(Arc::clone(&setup.environment))
            .with_network(setup.network)
            .with_hosts(setup.hosts.clone())
            .with_allow_unsandboxed(setup.allow_unsandboxed)
            .with_cache_roots(setup.cache_roots.clone())
            .with_output_cap(setup.limits.get_usize(LimitName::MaxToolResultBytes)),
        cancellation: cancellation.clone(),
        steering: snapshot.steering,
        tools,
        mcp: snapshot.mcp,
        host_tools: snapshot.host_tools,
        answer: Mutex::default(),
        thought: Mutex::default(),
        proposed: Mutex::default(),
        changing: Mutex::default(),
        compacting: Mutex::default(),
        reported: AtomicBool::new(false),
        announced: Mutex::default(),
        deciding: Mutex::default(),
        asking: Mutex::default(),
        saved: Mutex::default(),
        used: Mutex::default(),
        spent: snapshot.spent,
        setup,
    };

    // From here on the prompt can be refused, and nothing was recorded yet.
    let mut prompt_text = expanded;
    let mut typed = typed;
    let mut notes: Vec<(turn::NotePlacement, String)> = Vec::new();
    if let Some(extras) = &host.setup.extras {
        match extras.user_prompt(&host.scope(), &prompt_text) {
            Submitted::Send { prompt, context } => {
                if let Some(prompt) = prompt {
                    typed = turn::words_left(&typed, &prompt_text, &prompt);
                    prompt_text = prompt;
                }
                if let Some(context) = context {
                    notes.push((turn::NotePlacement::PromptSuffix, context));
                }
            }
            Submitted::Blocked(reason) => {
                server.send(&Message::Notification(message_chunk(
                    &session,
                    "agent_message_chunk",
                    &reason,
                )));
                return Message::Response(Response::ok(
                    queued.id,
                    json!({ "stopReason": "refusal" }),
                ));
            }
        }
        let news = extras.news();
        if !news.is_empty() {
            notes.push((
                turn::NotePlacement::PromptSuffix,
                turn::context_update(&news),
            ));
        }
    }
    if host.config.planning {
        notes.push((turn::NotePlacement::PromptPrefix, PLAN_MODE_NOTE.to_owned()));
    }
    // What the harness adds is saved apart from the user's words, so a reopened
    // session rebuilds this exact message.
    let text = notes.iter().fold(
        prompt_text.clone(),
        |text, (placement, note)| match placement {
            turn::NotePlacement::PromptPrefix => format!("{note}\n\n{text}"),
            _ => format!("{text}\n\n{note}"),
        },
    );
    // The prompt's images join the session here, so a prompt that would hold
    // too many is refused before the turn starts or anything is recorded.
    let parts = match host.images.adopt(queued.prompt, text, &history) {
        Ok(parts) => parts,
        Err(err) => {
            return Message::Response(Response::failed(Some(queued.id), RpcError::from_rune(&err)));
        }
    };

    server.record(
        &session,
        SessionEvent::UserMessage {
            text: prompt_text.clone(),
        },
    );
    if typed != prompt_text {
        server.record(
            &session,
            SessionEvent::Typed {
                text: typed.clone(),
            },
        );
    }
    let at = u64::try_from(history.len()).unwrap_or(u64::MAX);
    for (placement, text) in notes {
        let note = turn::JournalEntry::Note {
            at,
            placement,
            text,
        };
        server.record(&session, rune_session::conversation::journal_event(&note));
    }
    let title = host
        .setup
        .extras
        .as_ref()
        .filter(|_| history.is_empty() && !server.is_named(&session))
        .and_then(|extras| extras.title(&prompt_text));
    if let Some(title) = title {
        server.send(&Message::Notification(title_update(&session, &title)));
        server.record(&session, SessionEvent::TitleSet { title });
    }
    history.push_user_parts(parts);
    host.saved().turn = server.begin_turn(&session);
    server.show_prompt(&session, &shown);

    if let Some(extras) = &host.setup.extras {
        extras.turn_begins(&host.scope(), &typed);
    }
    let mut outcome = None;
    let mut run = || {
        outcome = Some(match server.refusal(&session) {
            Some(err) => Err(err),
            None => run_turn(&mut history, &host),
        });
    };
    match &host.setup.extras {
        Some(extras) => extras.around_turn(&host.scope(), &host.setup, &mut run),
        None => run(),
    }
    if let (Some(extras), Some(Ok(outcome))) = (&host.setup.extras, &outcome) {
        extras.turn_ran(&host.scope(), outcome);
    }
    let outcome = outcome
        .unwrap_or_else(|| Err(RuneError::new(ErrorCode::Internal, "the turn did not run")))
        .and_then(turn::TurnOutcome::into_strict);
    // It was stopped for that, and is no turn the user cancelled.
    let refused = server.refusal(&session);
    let outcome = refused.clone().map_or(outcome, Err);
    let last = host.count_used();
    if let Err(err) = &outcome {
        host.end_calls(err);
        // A turn that came to its end has said this. Any other cost money too.
        if let Some(last) = last.filter(|_| !host.reported.load(Ordering::SeqCst)) {
            host.report_context(last);
        }
    }
    let used = host.spent().take_tokens();
    let answered = |id: Id, mut answer: Value| {
        if let Some(usage) = used.as_ref().and_then(turn_usage) {
            answer["usage"] = usage;
        }
        Message::Response(Response::ok(id, answer))
    };
    if let Some(extras) = &host.setup.extras {
        extras.turn_ended(&host.scope(), outcome.as_ref());
    }

    match outcome {
        Ok(outcome) => {
            // The text has already reached the client, one delta per chunk as
            // it was produced. Only the record is written here: sending the
            // whole answer again would duplicate everything the client saw.
            host.save_outcome(&outcome);
            server.absorb(&session, history);
            if outcome.stop_reason == StopReason::ProviderFailure {
                return Message::Response(Response::failed(
                    Some(queued.id),
                    RpcError::from_rune(&RuneError::new(
                        ErrorCode::TransportFailure,
                        "the provider failed before the turn finished",
                    )),
                ));
            }
            server.retire_tools(&session);
            let mut answer = json!({ "stopReason": stop_reason(outcome.stop_reason) });
            let proof = host.setup.extras.as_ref();
            if let Some(proof) = proof.and_then(|extras| extras.proof(&outcome)) {
                // Not part of the answer, which a program reads as it stands.
                host.tell(&proof.line);
                answer["_meta"] = json!({ "rune": proof.facts });
            }
            answered(queued.id, answer)
        }
        Err(err)
            if refused.is_none()
                && (cancellation.is_cancelled() || err.code() == ErrorCode::Cancelled) =>
        {
            let turn = host.saved_turn();
            server.record(&session, SessionEvent::TurnCancelled { turn });
            server.absorb(&session, history);
            server.retire_tools(&session);
            answered(queued.id, json!({ "stopReason": "cancelled" }))
        }
        Err(err) => {
            server.record(
                &session,
                SessionEvent::TurnFailed {
                    turn: host.saved_turn(),
                    code: err.code(),
                    message: err.message().to_owned(),
                },
            );
            server.absorb(&session, history);
            server.retire_tools(&session);
            server.note(format_args!("the turn failed: {err}"));
            if rune_net::error::is_refusal(&err) {
                // Declined before an answer began, which ends a prompt the same
                // way as declining in the answer.
                host.say(err.hint().unwrap_or(err.message()));
                return answered(queued.id, json!({ "stopReason": "refusal" }));
            }
            if rune_net::error::is_limit(&err) {
                host.say(&limit_words(&err, &host.other_providers()));
            }
            Message::Response(Response::failed(Some(queued.id), RpcError::from_rune(&err)))
        }
    }
}

/// Says that a limit of the provider's account is reached, and where the
/// conversation can go on. It goes nowhere by itself: that is the user's to
/// choose, in the list their editor shows.
fn limit_words(err: &RuneError, others: &[String]) -> String {
    let mut said = err.message().to_owned();
    if let Some(hint) = err.hint() {
        said = format!("{said}\n\n{hint}");
    }
    if !others.is_empty() {
        said = format!(
            "{said}\n\nThis conversation can go on at another connected provider ({}): choose one \
             of its models in the model list, then send \"go on\".",
            others.join(", ")
        );
    }
    said
}

/// Returns the protocol stop reason for a turn outcome.
///
/// The loop's own names are internal; a client is told one of the reasons the
/// protocol defines.
#[must_use]
pub const fn stop_reason(reason: StopReason) -> &'static str {
    match reason {
        StopReason::Completed => "end_turn",
        StopReason::StepLimit
        | StopReason::Stalled
        | StopReason::TimeLimit
        | StopReason::SpendLimit => "max_turn_requests",
        StopReason::OutputLimit | StopReason::ObjectiveBudget => "max_tokens",
        StopReason::Refused | StopReason::ContentFilter => "refusal",
        StopReason::Cancelled => "cancelled",
        StopReason::ProviderFailure => "end_turn",
    }
}

impl Setup {
    fn new(config: ServerConfig) -> Self {
        Self {
            config,
            model_catalog: OnceLock::new(),
        }
    }

    /// What a session of this setup starts from.
    fn defaults(&self) -> Defaults {
        let mut config = SessionConfig::new(self.model.clone(), self.effort, self.mode);
        config.provider.clone_from(&self.provider);
        config.mode_chosen = self.mode_chosen;
        Defaults {
            config,
            roots: self.additional_roots.clone(),
            workspace: self.workspace.clone(),
        }
    }

    /// The models a session of this setup can be put on.
    fn choices(&self) -> Vec<ModelChoice> {
        self.extras
            .as_ref()
            .map(|extras| extras.models())
            .unwrap_or_default()
    }

    fn options(&self, config: &SessionConfig) -> Value {
        config_options(config, &self.choices())
    }

    /// The model a session is on, for the summary that lets it leave.
    fn earlier(&self, config: &SessionConfig, images: &Arc<SessionImages>) -> Earlier {
        let profile = self.profile(&config.model);
        Earlier {
            provider: self.provider.clone(),
            dialect: Box::new(WithImages {
                dialect: self.dialect.provider(),
                images: Arc::clone(images),
            }),
            endpoint: self.endpoint.clone(),
            effort: profile.effort(config.effort),
            compat: (profile.endpoint, profile.traits),
            context_window: profile.context_window,
            max_output: profile.max_output,
            routing: (
                self.requests.provider_order.clone(),
                self.requests.provider_strict,
            ),
            head_timeout_ms: self.requests.head_timeout_ms,
            model: config.model.clone(),
        }
    }

    /// Describes a model, from its name and endpoint when the embedding program
    /// supplied nothing better.
    fn profile(&self, model: &str) -> ModelProfile {
        if let Some(models) = &self.config.models {
            return models.profile(model);
        }
        let (endpoint, traits) = rune_net::compat::resolve(
            self.config.dialect.name(),
            Some(&self.config.endpoint.base_url),
            model,
        );
        ModelProfile {
            endpoint,
            traits,
            ..ModelProfile::default()
        }
    }

    /// Resolves capacity for the model captured at the start of a turn.
    ///
    /// What is known about the model decides. Without that, the default model
    /// retains its configured capacity, and changed models use
    /// the endpoint's listing, or the conservative default when no capacity is
    /// available. Discovery is deferred so startup and unchanged sessions do
    /// not need an extra network request, and never holds the session lock.
    fn context_window(&self, model: &str) -> u64 {
        if let Some(known) = self.profile(model).context_window {
            return known;
        }
        if model == self.config.model {
            return self.config.context_window;
        }
        let catalog = self.model_catalog.get_or_init(|| {
            rune_net::transport::list_models(
                &rune_net::transport::agent(),
                &self.config.endpoint,
                self.config.dialect.provider(),
                CONTEXT_LOOKUP_TIMEOUT,
            )
            .ok()
            .and_then(|body| {
                rune_net::catalog::from_endpoint_listing(self.config.dialect.name(), &body)
            })
            .unwrap_or_else(|| Catalog::new(self.config.dialect.name()))
        });
        catalog.metadata_or_default(model).usable_context()
    }
}

impl<W: Write + Send + 'static> Server<W> {
    /// Appends one event to a session log, reporting a failure without stopping.
    fn record(&self, session: &str, event: SessionEvent) {
        let recorded = {
            let Ok(mut sessions) = self.sessions.lock() else {
                return;
            };
            if sessions.refusal(session).is_some() {
                return;
            }
            sessions.record(session, event)
        };
        match recorded {
            Ok(report) => {
                if let Some(warning) = report.metadata_warning {
                    self.note(format_args!("warning: {warning}"));
                }
            }
            Err(err) => {
                self.note(format_args!("could not record an event: {err}"));
                // What the turn does next would be in no log, and no undo would know of it.
                self.cancel_session(session);
            }
        }
    }

    /// Whether a session has a name, which the client may have given it.
    fn is_named(&self, session: &str) -> bool {
        self.sessions
            .lock()
            .is_ok_and(|sessions| sessions.is_named(session))
    }

    /// Why the log of a session takes no more, when it does not.
    fn refusal(&self, session: &str) -> Option<RuneError> {
        self.sessions.lock().ok()?.refusal(session)
    }

    /// Starts a turn in a session's log, reporting a failure without stopping.
    fn begin_turn(&self, session: &str) -> u64 {
        let begun = self
            .sessions
            .lock()
            .map(|mut sessions| sessions.begin_turn(session));
        match begun {
            Ok(Ok(turn)) => turn,
            Ok(Err(err)) => {
                self.note(format_args!("could not record the turn: {err}"));
                0
            }
            Err(_) => 0,
        }
    }

    /// Clears the tool cancellation handle of a turn that has stopped.
    fn retire_tools(&self, session: &str) {
        if let Ok(mut turns) = self.active.lock()
            && let Some(active) = turns.get_mut(session)
        {
            active.tools = None;
        }
    }

    /// Replaces a session's conversation with what the turn produced.
    fn absorb(&self, session: &str, history: History) {
        if let Ok(mut sessions) = self.sessions.lock()
            && let Err(err) = sessions.absorb(session, history)
        {
            self.note(format_args!("could not retain the turn: {err}"));
        }
    }
}

/// The connection's dialect with the session's image bytes put into every
/// request it builds, including the summarizer's and the judge's, which do
/// not pass through `prepare_request`. Every other answer is the dialect's.
struct WithImages {
    dialect: &'static dyn Provider,
    images: Arc<SessionImages>,
}

impl Provider for WithImages {
    fn name(&self) -> &'static str {
        self.dialect.name()
    }
    fn reasoning_source(&self) -> &'static str {
        self.dialect.reasoning_source()
    }
    fn build_request(&self, plan: &RequestPlan) -> Result<Value> {
        let mut hydrated = plan.clone();
        self.images.hydrate(&mut hydrated);
        self.dialect.build_request(&hydrated)
    }
    fn request_path(&self) -> &'static str {
        self.dialect.request_path()
    }
    fn completion_path(&self, plan: &RequestPlan) -> Result<String> {
        self.dialect.completion_path(plan)
    }
    fn models_path(&self) -> Option<&'static str> {
        self.dialect.models_path()
    }
    fn reducer(&self) -> Box<dyn rune_net::stream::StreamReducer> {
        self.dialect.reducer()
    }
    fn reducer_for(&self, plan: &RequestPlan) -> Box<dyn rune_net::stream::StreamReducer> {
        self.dialect.reducer_for(plan)
    }
    fn extra_headers(&self) -> Vec<(&'static str, String)> {
        self.dialect.extra_headers()
    }
    fn capabilities(&self) -> rune_net::provider::ProviderCapabilities {
        self.dialect.capabilities()
    }
    fn validate(&self, plan: &RequestPlan) -> Result<()> {
        self.dialect.validate(plan)
    }
    fn limits(&self) -> rune_net::stream::Limit {
        self.dialect.limits()
    }
    fn routing(&self) -> rune_net::provider::Routing {
        self.dialect.routing()
    }
    fn replay_is_signed(&self, replay: &str) -> bool {
        self.dialect.replay_is_signed(replay)
    }
}

/// The host a turn runs against.
struct TurnHost<W: Write + Send + 'static> {
    /// The session's attached images, which every request carries.
    images: Arc<SessionImages>,
    /// The connection's dialect, given the session's image bytes.
    dialect: WithImages,
    server: Arc<Server<W>>,
    /// What the session runs with.
    setup: Arc<Setup>,
    session: String,
    config: SessionConfig,
    /// Capacity belonging to this turn's model, unaffected by later changes.
    context_window: AtomicU64,
    /// How requests to this turn's model are shaped.
    profile: ModelProfile,
    /// The key that routes the session's requests to the same cache.
    cache_key: Arc<OnceLock<String>>,
    /// The model that held the conversation until this one was chosen.
    earlier: Arc<Mutex<Option<Earlier>>>,
    /// What was approved for the session.
    rules: Arc<Mutex<RuleSet>>,
    context: ExecutionContext,
    cancellation: Cancellation,
    steering: Arc<SteeringQueue>,
    tools: Vec<ToolSpec>,
    mcp: Option<Arc<Client>>,
    /// Tools the client runs for this session.
    host_tools: Arc<Vec<HostTool>>,
    /// Answer text of the running step, as the client has been sent it.
    answer: Mutex<StreamedStep>,
    /// Reasoning of the running step, as the client has been sent it.
    thought: Mutex<StreamedStep>,
    /// The arguments of the call awaiting a decision and the diffs of what it
    /// would change, for its permission request.
    proposed: Mutex<(Value, Vec<Value>)>,
    /// The diffs of the changes that run now, by call: what they replace is gone
    /// once they have run.
    changing: Mutex<SortedMap<String, Vec<Value>>>,
    /// The summary being written, as the client knows it.
    compacting: Mutex<Option<String>>,
    /// Whether the client was told how full the window is at the end of this turn.
    reported: AtomicBool,
    /// The calls of this turn the client was told of, and whether each still runs as
    /// far as it knows.
    announced: Mutex<SortedMap<String, bool>>,
    /// The call being decided, which a permission request is about.
    deciding: Mutex<Option<String>>,
    /// Held while a call is decided: what a request shows is kept above, which
    /// children deciding at once would write over.
    asking: Mutex<()>,
    /// What this turn has written to the session's log.
    saved: Mutex<SavedTurn>,
    /// What the turn's requests used so far, how many there were, and what the
    /// last one used.
    used: Mutex<(Usage, u64, Usage)>,
    /// What the session has cost, this turn's requests included.
    spent: Arc<Mutex<Tally>>,
}

/// What a running turn has written to its session's log so far.
///
/// Responses and results are written as they arrive, so a session reopened
/// later, even after the process was killed, holds what the model saw.
#[derive(Default)]
struct SavedTurn {
    /// The turn's number in the log.
    turn: u64,
    /// Whether a response was written, which then holds the answer's text.
    response: bool,
    /// The calls written with no result yet.
    waiting: SortedSet<String>,
}

impl<W: Write + Send + 'static> TurnHost<W> {
    /// The permission mode and whether the session is planning, as they are set
    /// now: a change holds from the next call of the turn and of its children.
    fn mode_now(&self) -> (PermissionMode, bool) {
        self.server
            .sessions
            .lock()
            .ok()
            .and_then(|sessions| {
                let config = sessions.get(&self.session).ok()?.config();
                Some((config.mode, config.planning))
            })
            .unwrap_or((self.config.mode, self.config.planning))
    }

    /// The mode's own rules first, then what this session was granted. They are
    /// kept apart, so a later mode change starts from its own rules.
    fn rules_in(&self, mode: PermissionMode) -> RuleSet {
        let mut rules = (self.setup.rules)(mode);
        if let Ok(granted) = self.rules.lock() {
            for rule in granted.rules() {
                rules.push(rule.clone());
            }
        }
        rules
    }

    /// Whether plan mode refuses a tool, whatever the rules say of it.
    fn refused_by_plan(&self, planning: bool, name: &str) -> bool {
        planning
            && name != "update_plan"
            && !self.host_tool(name).is_some_and(|tool| tool.read_only)
            && !self
                .setup
                .registry
                .get(name)
                .is_some_and(rune_tools::Tool::is_read_only)
    }

    /// Settles a call by plan mode, the client's own word on its tools, the rules
    /// and, where those leave it open, the user.
    fn settle(&self, name: &str, target: Option<&str>, arguments: &Value) -> (Outcome, String) {
        // Plan mode is enforced before any rule or mode, so no rule, mode or
        // approval lets a change through while the session is planning.
        let host_tool = self.host_tool(name);
        let (mode, planning) = self.mode_now();
        if self.refused_by_plan(planning, name) {
            let decision = rune_policy::decision::Decision::matched(
                Outcome::Deny,
                rune_policy::decision::Layer::Session,
                "plan mode",
            );
            return (decision.outcome, decision.explain());
        }
        let rules = self.rules_in(mode);
        // The client defined the tool and runs it, so its definition is its
        // approval unless it asked to approve each call. A question is one to the
        // user already. A refusal the user wrote still holds.
        let question = self.asks_the_user(name);
        if question || host_tool.is_some_and(|tool| !tool.requires_approval) {
            let decision = rules.evaluate(name, target.unwrap_or(""), Outcome::Allow);
            return if decision.is_written_refusal() {
                (Outcome::Deny, decision.explain())
            } else {
                let why = if question {
                    "a question to the user"
                } else {
                    "a tool the client defined"
                };
                (Outcome::Allow, why.to_owned())
            };
        }
        if let Some(extras) = &self.setup.extras {
            let call = AskedCall {
                name,
                target,
                arguments,
                rules: &rules,
                mode,
            };
            return match extras.settle(&self.scope(), &self.setup, &call) {
                Settled::Allow(why) => (Outcome::Allow, why),
                Settled::Deny(why) => (Outcome::Deny, why),
                Settled::Ask(why) => self.request_permission(name, target, why.as_deref()),
            };
        }
        let (outcome, reason) =
            turn::decide_call_in_workspace(&rules, mode, name, target, self.context.workspace());
        match outcome {
            // The client is the reviewer for a call the rules left open.
            Outcome::Ask => self.request_permission(name, target, None),
            resolved => (resolved, reason),
        }
    }

    /// Waits for the call another child or the turn itself is deciding.
    fn one_decision(&self) -> std::sync::MutexGuard<'_, ()> {
        self.asking
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// This turn, as the session's own parts see it.
    fn scope(&self) -> TurnScope<'_> {
        TurnScope {
            host: self,
            session: &self.session,
            number: self.saved_turn(),
        }
    }

    /// Tells the user something that is no part of the answer.
    fn tell(&self, text: &str) {
        self.server.tell(&self.session, "agent_thought_chunk", text);
    }

    /// Tells the user something the turn ends on, apart from what the model said.
    fn say(&self, text: &str) {
        let gap = if self.saved().response { "\n\n" } else { "" };
        self.server.send(&Message::Notification(message_chunk(
            &self.session,
            "agent_message_chunk",
            &format!("{gap}{text}"),
        )));
    }

    /// The window of this turn's model, as far as it is known by now.
    fn window(&self) -> u64 {
        self.context_window.load(Ordering::Relaxed)
    }

    fn saved(&self) -> std::sync::MutexGuard<'_, SavedTurn> {
        self.saved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Counts what the turn's requests used, however it ended, and returns what the
    /// last one did, when there was one.
    fn count_used(&self) -> Option<Usage> {
        let (usage, requests, last) = self
            .used
            .lock()
            .map(|mut used| std::mem::take(&mut *used))
            .unwrap_or_default();
        if let Some(models) = &self.setup.models {
            let model = &self.config.model;
            models.used(
                self.place(),
                HelperKind::Main,
                None,
                model,
                &usage,
                requests,
            );
        }
        drop(self.spent());
        (requests > 0).then_some(last)
    }

    /// Where a record of spending books the turn.
    fn place(&self) -> rune_session::usage::Place<'_> {
        rune_session::usage::Place {
            folder: self.context.workspace.as_str(),
            session: &self.session,
        }
    }

    /// Counts one request of the turn's own steps.
    fn count_step(&self, usage: &Usage) {
        if let Ok(mut used) = self.used.lock() {
            used.0 = used.0.merge_sum(*usage);
            used.1 = used.1.saturating_add(1);
            used.2 = *usage;
        }
        self.charge(None, &self.config.model, usage);
    }

    /// Adds a request to what the session has cost and the turn has used.
    fn charge(&self, provider: Option<&str>, model: &str, usage: &Usage) {
        match &self.setup.models {
            Some(models) => models.charge(&mut self.spent(), provider, model, usage),
            None => self.spent().add("", model, usage, None),
        }
    }

    /// Reports how full the context window is, which is the size of the request
    /// `last` and its answer, and what the session has cost.
    ///
    /// A provider that does not count has said nothing of the window, so the client
    /// keeps what it shows.
    fn report_context(&self, last: Usage) {
        let Some(tokens) = reported_tokens(last) else {
            return;
        };
        drop(self.spent());
        let cost = self
            .server
            .sessions
            .lock()
            .ok()
            .and_then(|sessions| sessions.get(&self.session).ok()?.cost());
        self.server.send(&Message::Notification(usage_update(
            &self.session,
            tokens,
            self.window(),
            cost,
        )));
    }

    /// Writes what a request used as it ends, so that it counts however the turn
    /// does.
    fn log_usage(&self, usage: &Usage) {
        if let Some(event) = rune_session::conversation::usage_event(usage) {
            self.server.record(&self.session, event);
        }
    }

    /// Counts a finished request that is none of the turn's own steps.
    fn count(&self, kind: HelperKind, provider: Option<&str>, model: &str, usage: &Usage) {
        self.charge(provider, model, usage);
        if let Some(models) = &self.setup.models {
            models.used(self.place(), kind, provider, model, usage, 1);
        }
    }

    /// Counts a summary under the model that wrote it: the one the conversation
    /// left, `by`, or the turn's own.
    fn count_summary(&self, usage: &Usage, by: Option<&Earlier>) {
        let (provider, model) = by.map_or((None, &self.config.model), |by| {
            (by.provider.as_deref(), &by.model)
        });
        self.count(HelperKind::Compaction, provider, model, usage);
    }

    /// What the session has cost, with every request so far in it.
    fn spent(&self) -> std::sync::MutexGuard<'_, Tally> {
        let mut spent = self
            .spent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(models) = &self.setup.models {
            models.settle(self.place(), &mut spent);
        }
        spent
    }

    /// Returns the number this turn has in the session's log.
    fn saved_turn(&self) -> u64 {
        self.saved().turn
    }

    /// Writes a call's result, as the conversation holds it.
    fn save_result(&self, result: &turn::CallResult) {
        self.saved().waiting.remove(&result.call.id);
        self.server.record(
            &self.session,
            SessionEvent::ToolResult {
                call_id: result.call.id.clone(),
                ok: !result.output.is_error,
                output: result.output.text.clone(),
            },
        );
    }

    /// Writes what a finished turn has not written yet, and that it finished.
    fn save_outcome(&self, outcome: &turn::TurnOutcome) {
        for call in &outcome.calls {
            if self.saved().waiting.contains(&call.call.id) {
                self.save_result(call);
            }
        }
        let turn = self.saved_turn();
        if !self.saved().response && !outcome.text.is_empty() {
            let text = outcome.text.clone();
            self.server
                .record(&self.session, SessionEvent::AssistantMessage { turn, text });
        }
        self.server
            .record(&self.session, SessionEvent::TurnFinished { turn });
    }

    /// Returns the client's tool of this name, when it defined one.
    fn host_tool(&self, name: &str) -> Option<&HostTool> {
        self.host_tools.iter().find(|tool| tool.name == name)
    }

    /// Sends a streamed delta, leaving out what a restarted step repeats.
    fn stream(&self, text: &Mutex<StreamedStep>, kind: &str, delta: &str) {
        let chunk = match text.lock() {
            Ok(mut text) => text.accept(delta),
            Err(_) => Some(delta.to_owned()),
        };
        if let Some(chunk) = chunk {
            self.server.send(&Message::Notification(message_chunk(
                &self.session,
                kind,
                &chunk,
            )));
        }
    }

    /// Reports a tool call to the client: one that runs, or is `pending` for ever.
    fn announce(&self, call: &turn::PreparedCall, status: &str) {
        let arguments: Value = serde_json::from_str(&call.arguments).unwrap_or(Value::Null);
        let target = turn::permission_target_for(&self.setup.registry, &call.name, &arguments);
        let diffs = self.diffs(&call.name, &arguments);
        if let Ok(mut announced) = self.announced.lock() {
            announced.insert(call.id.clone(), true);
        }
        let mut told = tool_call(
            &self.session,
            &call.id,
            &call.name,
            target.as_deref(),
            &arguments,
            self.context.workspace(),
            &diffs,
        );
        told.params["update"]["status"] = status.into();
        self.server.send(&Message::Notification(told));
        if !diffs.is_empty()
            && let Ok(mut changing) = self.changing.lock()
        {
            changing.insert(call.id.clone(), diffs);
        }
    }

    /// Makes room for a request where the conversation no longer fits, and gives it the
    /// session's images.
    fn fit_request(
        &self,
        history: &mut History,
        plan: &mut RequestPlan,
        client: &dyn rune_net::fetch::Fetch,
    ) -> Result<()> {
        // Before compacting, whose summary request costs money too.
        self.check_spending()?;
        // Image bytes are supplied first so the size estimate counts them.
        self.images.hydrate(plan);
        let served = self
            .setup
            .models
            .as_ref()
            .and_then(|models| models.served_window(self, client, plan));
        if let Some(served) = &served {
            self.context_window.store(served.tokens, Ordering::Relaxed);
        }
        let window = served.as_ref().map_or_else(
            || rune_agent::compaction::Window(self.window()),
            rune_agent::compaction::ServedWindow::to_fit,
        );
        let earlier = self.earlier.lock().map_or(None, |mut slot| slot.take());
        if let Some(earlier) = earlier {
            rune_agent::earlier::make_room(history, plan, self, client, window, &earlier)?;
            self.images.hydrate(plan);
        }
        if rune_agent::compaction::auto_compact(history, plan, self, client, window)
            .map_err(|err| match &served {
                Some(served) => served.explain(err),
                None => err,
            })?
            .is_some()
        {
            // The request was rebuilt from the compacted history.
            self.images.hydrate(plan);
        }
        Ok(())
    }

    /// Tells a client that shows it how the summary of the conversation stands.
    fn tell_compaction(&self, id: &str, status: &str) {
        if self.server.abilities().compaction {
            self.server
                .send(&Message::Notification(crate::session::compaction_update(
                    &self.session,
                    id,
                    status,
                )));
        }
    }

    /// Ends the summary that is being written, when there is one.
    fn end_compaction(&self, status: &str) {
        let id = self.compacting.lock().map_or(None, |mut slot| slot.take());
        if let Some(id) = id {
            self.tell_compaction(&id, status);
        }
    }

    /// The same for one that came to nothing.
    fn abandon_compaction(&self) {
        self.end_compaction(if self.cancellation.is_cancelled() {
            "cancelled"
        } else {
            "failed"
        });
    }

    fn has_ended(&self, call: &str) {
        if let Ok(mut announced) = self.announced.lock()
            && let Some(runs) = announced.get_mut(call)
        {
            *runs = false;
        }
    }

    /// Tells the client that the calls it still shows as running are over, with what
    /// the turn ended on.
    fn end_calls(&self, err: &RuneError) {
        let open = self
            .announced
            .lock()
            .map(|mut announced| std::mem::take(&mut *announced))
            .unwrap_or_default();
        let why = if self.cancellation.is_cancelled() || err.code() == ErrorCode::Cancelled {
            "the user stopped this call before it finished".to_owned()
        } else {
            format!(
                "the turn failed before this call finished: {}",
                err.message()
            )
        };
        for (call, _) in open.iter().filter(|(_, runs)| **runs) {
            self.server.send(&Message::Notification(tool_call_update(
                &self.session,
                call,
                "failed",
                Vec::new(),
                &why,
            )));
        }
    }

    /// The diffs of what a call would change, as long as it has not run.
    fn diffs(&self, name: &str, arguments: &Value) -> Vec<Value> {
        let workspace = rune_agent::acting::workspace(self.context.workspace());
        let changes = rune_tools::preview::proposed_changes(name, arguments, &workspace);
        crate::session::diffs(&changes, &workspace)
    }

    /// Asks the client to resolve a call the rules left open.
    ///
    /// `why` is shown with the call when there is more to say than that no rule
    /// covers it.
    fn request_permission(
        &self,
        name: &str,
        target: Option<&str>,
        why: Option<&str>,
    ) -> (Outcome, String) {
        self.request_permission_for(name, target, why, true)
    }

    /// Asks as [`Self::request_permission`] does. Unless `lasting`, the answer
    /// covers this one call and the client is not offered more.
    fn request_permission_for(
        &self,
        name: &str,
        target: Option<&str>,
        why: Option<&str>,
        lasting: bool,
    ) -> (Outcome, String) {
        let option = match self.ask_client(name, target, why, lasting) {
            Ok(option) => option,
            Err(reason) => return (Outcome::Deny, reason),
        };
        match option.as_str() {
            "allow_once" => (Outcome::Allow, format!("the user allowed {name} once")),
            "allow_always" if lasting => {
                if let Ok(mut rules) = self.rules.lock() {
                    crate::session::grant(&mut rules, name, target);
                }
                (
                    Outcome::Allow,
                    format!("the user allowed {name} for the rest of the session"),
                )
            }
            _ => (Outcome::Deny, format!("the user rejected {name}")),
        }
    }

    /// Whether a call is a question the client can show.
    fn asks_the_user(&self, name: &str) -> bool {
        name == QUESTION_TOOL && self.server.abilities().questions
    }

    /// Shows the session as waiting for the user, until the guard is dropped.
    fn waiting(&self, question: &str) -> Option<rune_session::live::Waiting> {
        let sessions = self.server.sessions.lock().ok()?;
        let activity = sessions.activity(&self.session)?;
        drop(sessions);
        Some(activity.waiting(question, &self.secrets()))
    }

    /// Puts the model's questions to the user.
    fn ask_questions(&self, arguments: &Value, context: &ExecutionContext) -> Result<ToolOutput> {
        let first = arguments
            .pointer("/questions/0/question")
            .and_then(Value::as_str);
        let _waiting = self.waiting(first.unwrap_or_default());
        AskUserQuestion::new(Arc::new(crate::questions::Form {
            server: Arc::clone(&self.server),
            session: self.session.clone(),
            cancellation: self.cancellation.clone(),
        }))
        .call(arguments, context)
    }

    /// Has the client shown what an MCP server says of a call while it runs, as
    /// updates of that call. A child's call is one it has not been told of.
    fn passing_on_progress(
        &self,
        name: &str,
        context: &ExecutionContext,
    ) -> Option<ExecutionContext> {
        if !name.starts_with("mcp_") || rune_agent::acting::name().is_some() {
            return None;
        }
        // These calls run one at a time, so the one decided last is running.
        let call = self.deciding.lock().ok()?.clone()?;
        let (server, session) = (Arc::clone(&self.server), self.session.clone());
        Some(context.telling(move |line| {
            server.send(&Message::Notification(tool_call_update(
                &session,
                &call,
                "in_progress",
                Vec::new(),
                line,
            )));
        }))
    }

    /// Runs a call that was decided.
    fn run_call(
        &self,
        name: &str,
        arguments: &Value,
        context: &ExecutionContext,
    ) -> Result<ToolOutput> {
        if self.host_tool(name).is_some() {
            self.context.check_cancelled()?;
            let params = crate::host_tools::call_params(&self.session, name, arguments);
            let output = match self.server.call_client(
                crate::host_tools::CALL_METHOD,
                params,
                &self.cancellation,
                Some(HOST_TOOL_TIMEOUT),
            ) {
                ClientAnswer::Result(answer) => crate::host_tools::output(&answer),
                ClientAnswer::Error(error) => ToolOutput::failure(format!(
                    "the client could not run `{name}`: {}",
                    error.message
                )),
                ClientAnswer::TimedOut => ToolOutput::failure(format!(
                    "the client did not answer `{name}` within {} s",
                    HOST_TOOL_TIMEOUT.as_secs()
                )),
                ClientAnswer::Cancelled => {
                    self.context.check_cancelled()?;
                    ToolOutput::failure(format!("the call to `{name}` was cancelled"))
                }
            };
            self.context.check_cancelled()?;
            return Ok(output);
        }
        if self.asks_the_user(name) {
            return self.ask_questions(arguments, context);
        }
        if let Some(client) = &self.mcp
            && client.tools().iter().any(|tool| tool.name == name)
        {
            self.context.check_cancelled()?;
            let output = match client.call_followed(
                name,
                arguments,
                &|| self.context.check_cancelled().is_err(),
                &|line| context.progress(line),
            ) {
                Ok(outcome) => rune_tools::mcp_tools::tool_output(&outcome, context.accepts_images),
                Err(err) => ToolOutput::from_error(&err),
            };
            self.context.check_cancelled()?;
            return Ok(output);
        }
        if let Some(extras) = &self.setup.extras
            && let Some(output) =
                extras.execute(&self.scope(), &self.setup, name, arguments, context)
        {
            return output;
        }
        self.setup.registry.call(name, arguments, context)
    }

    /// Asks whether commands may reach `host`, a name with its port. No rule
    /// and no mode answers this.
    fn ask_about_host(&self, host: &str, arguments: &Value) -> HostAnswer {
        let why = format!(
            "Let the command reach {host}? It failed after it was refused this host, and runs \
             again if you allow it."
        );
        let command = arguments.get("command").and_then(Value::as_str);
        let _one = self.one_decision();
        match self
            .ask_client("shell", command, Some(&why), true)
            .as_deref()
        {
            // A stopped turn answers its questions with a no.
            _ if self.cancellation.is_cancelled() || rune_agent::acting::stopped() => {
                HostAnswer::Unanswered
            }
            Ok("allow_once") => HostAnswer::Once,
            Ok("allow_always") => HostAnswer::Session,
            Ok(_) => HostAnswer::No,
            Err(_) => HostAnswer::Unanswered,
        }
    }

    /// Puts a question about a call to the client and returns the option it
    /// chose, or why there is no answer.
    fn ask_client(
        &self,
        name: &str,
        target: Option<&str>,
        why: Option<&str>,
        lasting: bool,
    ) -> std::result::Result<String, String> {
        // The client matches the request to the call it will be told about, so
        // both carry the call's own identifier.
        let child = rune_agent::acting::name();
        let call = self
            .deciding
            .lock()
            .ok()
            .and_then(|call| call.clone())
            // A child's call is one the client has not been told of.
            .filter(|_| child.is_none())
            .unwrap_or_else(|| {
                let reference = self.server.next_request.fetch_add(1, Ordering::SeqCst);
                format!("call-{reference}")
            });
        let workspace = rune_agent::acting::workspace(self.context.workspace());
        let (mut arguments, mut content) = self
            .proposed
            .lock()
            .map(|proposed| proposed.clone())
            .unwrap_or_default();
        if arguments.is_null() && name == "shell" {
            // A question about a command of the call that is running already.
            arguments = json!({ "command": target });
        }
        if let Some(why) = why {
            content.push(json!({"type": "content", "content": text_block(why)}));
        }
        let mut tool_call = json!({
            "toolCallId": call,
            "title": match child {
                Some(child) => format!("Agent {child}: {}", tool_title(name, target)),
                None => tool_title(name, target),
            },
            "name": name,
            "kind": kind_for_name(name),
            "status": "pending",
        });
        if !content.is_empty() {
            tool_call["content"] = Value::Array(content);
        }
        // What a client decides by itself, it decides by these.
        let locations = crate::session::locations(name, &arguments, &workspace);
        if !locations.is_empty() {
            tool_call["locations"] = locations.into();
        }
        if !arguments.is_null() {
            tool_call["rawInput"] = arguments;
        }
        let mut options =
            vec![json!({"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"})];
        if lasting {
            options.push(json!({
                "optionId": "allow_always", "name": "Allow for this session", "kind": "allow_always",
            }));
        }
        options.push(json!({"optionId": "reject_once", "name": "Reject", "kind": "reject_once"}));
        let params = json!({
            "sessionId": self.session,
            "toolCall": tool_call,
            "options": options,
        });
        if let Some(extras) = &self.setup.extras {
            extras.notify(
                &self.scope(),
                "approval_needed",
                &format!("approve {name}: {}", target.unwrap_or(name)),
            );
        }
        let question = rune_session::live::approval_question(name, target.unwrap_or_default());
        let _waiting = self.waiting(&question);
        let answer = match self
            .server
            .ask("session/request_permission", params, &self.cancellation)
        {
            Ok(answer) => answer,
            Err(NoAnswer::None) if self.cancellation.is_cancelled() => {
                return Err("the user stopped the turn".to_owned());
            }
            Err(NoAnswer::None) => return Err(format!("the approval for {name} was not answered")),
            Err(NoAnswer::TimedOut(limit)) => {
                return Err(format!(
                    "nobody answered the approval for {name} within {limit} ms \
                     (`acp_permission_timeout_ms`), so it did not run"
                ));
            }
        };
        let outcome = answer.get("outcome");
        let said = |field: &str| outcome?.get(field)?.as_str();
        // The answer to a question that is taken away because the user stops the
        // turn. The client says so in a message of its own too, which may be late.
        if said("outcome") == Some("cancelled") {
            self.cancellation.cancel();
            self.context.cancellation().cancel();
            return Err("the user stopped the turn".to_owned());
        }
        Ok(said("optionId").unwrap_or("reject_once").to_owned())
    }
}

impl<W: Write + Send + 'static> turn::LateWork for TurnHost<W> {
    fn ready(&self) -> bool {
        self.setup
            .extras
            .as_ref()
            .is_some_and(|extras| extras.late_ready())
    }

    fn take(&self) -> Vec<turn::Arrival> {
        self.setup.extras.as_ref().map_or_else(Vec::new, |extras| {
            extras.late_take(&self.scope(), &self.setup)
        })
    }

    fn wait(&self) -> bool {
        self.setup
            .extras
            .as_ref()
            .is_some_and(|extras| extras.late_wait(&self.scope()))
    }
}

impl<W: Write + Send + 'static> Host for TurnHost<W> {
    rune_agent::host_without!(answer_note, limit_wait);

    fn host_refused(&self, host: &str, arguments: &Value) -> HostAnswer {
        self.ask_about_host(host, arguments)
    }

    fn late_work(&self) -> Option<&dyn turn::LateWork> {
        Some(self)
    }

    /// The stop reason says that the provider declined, and not for what.
    fn refused(&self, category: Option<&str>) {
        self.say(&rune_net::error::refusal_words(category));
    }

    /// Someone is there to watch the retries and to stop them.
    fn retry_policy(&self, max_attempts: usize) -> rune_agent::retry::RetryPolicy {
        rune_agent::retry::RetryPolicy::interactive(max_attempts)
    }

    fn record_child_usage(&self, provider: Option<&str>, model: &str, usage: &Usage) {
        self.count(HelperKind::Main, provider, model, usage);
        self.log_usage(usage);
    }

    fn request_cut(&self, usage: &Usage) {
        self.count_step(usage);
        self.log_usage(usage);
    }

    fn prepare_request(
        &self,
        history: &mut History,
        plan: &mut RequestPlan,
        client: &dyn rune_net::fetch::Fetch,
    ) -> Result<()> {
        let prepared = self.fit_request(history, plan, client);
        self.abandon_compaction();
        prepared
    }

    fn compact_now(
        &self,
        history: &mut History,
        client: &dyn rune_net::fetch::Fetch,
        reason: turn::CompactReason,
    ) -> Result<bool> {
        let turn::CompactReason::Overflow { target_tokens, .. } = reason;
        let compacted = rune_agent::compaction::compact_now(history, self, client, target_tokens);
        self.abandon_compaction();
        compacted
    }

    fn dialect(&self) -> &dyn Provider {
        &self.dialect
    }

    fn endpoint(&self) -> std::borrow::Cow<'_, Endpoint> {
        std::borrow::Cow::Borrowed(&self.setup.endpoint)
    }

    fn model(&self) -> String {
        self.config.model.clone()
    }

    fn instructions(&self) -> String {
        let config = &self.setup;
        if let Some(extras) = &config.extras {
            return extras.instructions();
        }
        let mut instructions = config.instructions.clone();
        if let Some(loader) = config.instruction_loader {
            instructions.push_str("\n\n");
            instructions.push_str(&loader(
                self.context.workspace(),
                &config.paths.config_root,
                &config.limits,
            ));
        }
        instructions.push_str("\n\nThe workspace is ");
        instructions.push_str(self.context.workspace().as_str());
        instructions.push('.');
        instructions
    }

    fn stable_instructions_len(&self) -> usize {
        self.setup
            .extras
            .as_ref()
            .map_or(0, |extras| extras.stable_instructions_len())
    }

    fn step_appendix(
        &self,
        history: &History,
        results: &[turn::CallResult],
    ) -> Option<turn::Appendix> {
        self.setup.extras.as_ref()?.step_appendix(history, results)
    }

    fn tools(&self) -> Vec<ToolSpec> {
        self.tools.clone()
    }

    fn tool_activity(&self, name: &str) -> Option<rune_tools::Activity> {
        if let Some(tool) = self.host_tool(name) {
            return Some(if tool.read_only {
                rune_tools::Activity::Read
            } else {
                rune_tools::Activity::Execute
            });
        }
        self.setup.registry.activity(name)
    }

    fn reads_only_the_workspace(&self, name: &str) -> bool {
        self.host_tool(name).is_none()
    }

    fn tool_permission_target(&self, name: &str, arguments: &Value) -> Option<String> {
        turn::permission_target_for(&self.setup.registry, name, arguments)
    }

    #[cfg(not(target_family = "wasm"))]
    fn concurrent_tool_host(&self, name: &str) -> Option<&(dyn Host + Sync)> {
        if let Some(tool) = self.host_tool(name) {
            return tool.read_only.then_some(self);
        }
        // Children read, or change files in copies of their own.
        if name == "subagent" && self.setup.extras.is_some() {
            return Some(self);
        }
        self.setup
            .registry
            .get(name)?
            .is_read_only()
            .then_some(self)
    }

    fn effort(&self) -> Effort {
        self.profile.effort(self.config.effort)
    }

    fn compat(&self, model: &str) -> (EndpointCompat, ModelTraits) {
        if model == self.config.model {
            return (self.profile.endpoint, self.profile.traits);
        }
        // Another model, such as the one that writes summaries.
        let profile = self.setup.profile(model);
        (profile.endpoint, profile.traits)
    }

    fn context_window(&self) -> Option<u64> {
        Some(self.window())
    }

    fn max_output_tokens(&self) -> Option<u64> {
        self.profile.max_output
    }

    fn lowest_effort(&self) -> Effort {
        turn::lowest_accepted_effort(self)
    }

    fn compaction_model(&self) -> Option<String> {
        self.setup.requests.compaction_model.clone()
    }

    fn compaction_window(&self) -> Option<u64> {
        let model = self.compaction_model()?;
        self.setup.profile(&model).context_window
    }

    fn observed_overflow(&self, model: &str, tokens: u64) {
        if let Some(models) = &self.setup.models {
            models.observed_overflow(model, tokens);
        }
    }

    fn provider_order(&self) -> Vec<String> {
        self.setup.requests.provider_order.clone()
    }

    fn provider_strict(&self) -> bool {
        self.setup.requests.provider_strict
    }

    fn fast_mode(&self) -> bool {
        self.setup.requests.fast_mode
    }

    fn temperature(&self) -> Option<f64> {
        self.setup.requests.temperature
    }

    fn provider_head_timeout_ms(&self) -> Option<u64> {
        self.setup.requests.head_timeout_ms
    }

    fn conversation(&self) -> Option<String> {
        Some(rune_net::providers::conversation_named(&self.session))
    }

    fn cache_key(&self) -> Option<String> {
        let key = self.cache_key.get_or_init(|| {
            rune_net::provider::prefix_cache_key(&self.instructions(), &self.tools)
        });
        Some(key.clone())
    }

    fn context_replaced(
        &self,
        report: &rune_agent::compaction::CompactionReport,
        by: Option<&Earlier>,
    ) {
        if let Some(extras) = &self.setup.extras {
            extras.context_replaced();
        }
        self.count_summary(&report.usage, by);
        self.end_compaction("completed");
    }

    fn compaction_abandoned(&self, usage: &Usage, by: Option<&Earlier>) {
        self.count_summary(usage, by);
    }

    fn other_providers(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for choice in self.setup.extras.iter().flat_map(|extras| extras.models()) {
            if Some(&choice.provider) != self.setup.provider.as_ref()
                && !names.contains(&choice.provider)
            {
                names.push(choice.provider);
            }
        }
        names
    }

    fn step_cost(&self, provider: Option<&str>, model: &str, usage: &Usage) -> Option<u64> {
        self.setup.models.as_ref()?.cost(provider, model, usage)
    }

    fn check_spending(&self) -> Result<()> {
        let limits = &self.setup.limits;
        let name = LimitName::SessionSpendCents;
        // One that a flag or a variable gave this run comes first, as in the terminal.
        let given = limits
            .source(name)
            .is_some_and(|layer| layer >= Layer::Environment);
        let (limit, hint) = match self.config.spend_limit.filter(|_| !given) {
            Some(set) => (
                Some(set).filter(|micros| *micros > 0),
                "it was set in this session: raise it with /budget in a terminal, start Rune with --limit session_spend_cents=<cents>, or start a new session",
            ),
            None => (
                limits
                    .get(name)
                    .value()
                    .map(|cents| cents.saturating_mul(10_000)),
                "raise session_spend_cents, or start a new session",
            ),
        };
        rune_agent::spend_limit::check(self.spent().cost().known, limit, "session")
            .map_err(|err| err.with_hint(hint))
    }

    fn observe_response(&self, outcome: &rune_net::transport::StreamOutcome) {
        self.count_step(&outcome.usage);
        let (message, _) = turn::answer_turn(outcome);
        if message.parts.is_empty() {
            self.log_usage(&outcome.usage);
            return;
        }
        let events = match rune_session::conversation::message_events(
            &message,
            self.saved_turn(),
            str::to_owned,
        ) {
            Ok(events) => events,
            Err(err) => {
                self.server
                    .note(format_args!("could not record a response: {err}"));
                return;
            }
        };
        {
            let mut saved = self.saved();
            saved.response = true;
            for (id, _, _) in message.tool_calls() {
                saved.waiting.insert(id.to_string());
            }
        }
        for event in events {
            self.server.record(&self.session, event);
        }
        self.log_usage(&outcome.usage);
    }

    fn pre_tool_outcome(&self, call: &turn::PreparedCall) -> Result<turn::PreToolOutcome> {
        match &self.setup.extras {
            Some(extras) => extras.pre_tool(&self.scope(), call),
            None => Ok(turn::PreToolOutcome::Allow),
        }
    }

    fn before_replacing(&self, raw: &str, path: &Utf8Path, mixed: bool) {
        if let Some(extras) = &self.setup.extras {
            extras.before_replacing(&self.scope(), raw, path, mixed);
        }
    }

    fn post_tool_effect(&self, result: &turn::CallResult) -> Option<turn::PostToolEffect> {
        self.setup.extras.as_ref()?.post_tool(&self.scope(), result)
    }

    fn turn_end(&self, text: &str, continues: u32) -> Option<(String, String)> {
        self.setup
            .extras
            .as_ref()?
            .turn_end(&self.scope(), text, continues)
    }

    fn pre_compact(&self, automatic: bool) {
        let count = self.server.next_request.fetch_add(1, Ordering::SeqCst);
        let id = format!("compaction-{}-{count}", self.saved_turn());
        self.tell_compaction(&id, "in_progress");
        if let Ok(mut slot) = self.compacting.lock() {
            *slot = Some(id);
        }
        if let Some(extras) = &self.setup.extras {
            extras.pre_compact(&self.scope(), automatic);
        }
    }

    fn accepts_images(&self) -> bool {
        self.profile.images && self.dialect.capabilities().images
    }

    fn tool_attachments(&self, result: &turn::CallResult) -> Vec<rune_net::message::ContentPart> {
        let image = result.output.image.as_ref().filter(|_| result.executed);
        image
            .map(|image| self.images.attach(image))
            .into_iter()
            .collect()
    }

    fn decide_outside_sandbox(
        &self,
        command: Option<&str>,
        _arguments: &Value,
    ) -> (Outcome, String) {
        let _one = self.one_decision();
        self.request_permission_for(
            "shell",
            command,
            Some(
                "Run this command outside the sandbox? It can then change and delete any file of yours. This covers this one command.",
            ),
            false,
        )
    }

    fn decide_private_network(&self, target: Option<&str>) -> (Outcome, String) {
        let (outcome, reason) =
            turn::private_network_by_rules(&self.rules_in(self.mode_now().0), target);
        if outcome != Outcome::Ask {
            return (outcome, reason);
        }
        // The user's own decision, whatever the mode.
        self.request_permission(
            "web_fetch_private",
            Some(target.unwrap_or("web_fetch_private")),
            Some(&reason),
        )
    }

    fn deciding(&self, call: &turn::PreparedCall) {
        if let Ok(mut deciding) = self.deciding.lock() {
            *deciding = Some(call.id.clone());
        }
    }

    fn step_results(&self, results: &[turn::CallResult]) {
        for result in results {
            self.save_result(result);
        }
    }

    fn journal(&self, entry: &turn::JournalEntry) {
        self.server.record(
            &self.session,
            rune_session::conversation::journal_event(entry),
        );
    }

    fn emit(&self, event: Event) {
        match event {
            Event::SteeringApplied { text, .. } => {
                if let Some(extras) = &self.setup.extras {
                    extras.steered(&text);
                }
                self.server
                    .record(&self.session, SessionEvent::UserMessage { text });
            }
            Event::TextDelta { delta } => self.stream(&self.answer, "agent_message_chunk", &delta),
            Event::ReasoningDelta { delta } => {
                self.stream(&self.thought, "agent_thought_chunk", &delta);
            }
            Event::TurnStarted { .. } => {
                for text in [&self.answer, &self.thought] {
                    if let Ok(mut text) = text.lock() {
                        text.begin();
                    }
                }
            }
            Event::StepRestarted { .. } => {
                for text in [&self.answer, &self.thought] {
                    if let Ok(mut text) = text.lock() {
                        text.restart();
                    }
                }
            }
            Event::ToolStarted { call, .. } => self.announce(&call, "in_progress"),
            Event::ToolFinished { call, output, .. } => {
                self.has_ended(&call.id);
                let mut content = self
                    .changing
                    .lock()
                    .ok()
                    .and_then(|mut changing| changing.remove(&call.id))
                    .unwrap_or_default();
                let status = if output.is_error {
                    // It says what went wrong, and nothing was changed.
                    content.clear();
                    "failed"
                } else {
                    "completed"
                };
                // The result as the model received it, so a client can show
                // what a command printed or a read returned, as a replayed
                // session already does.
                self.server.send(&Message::Notification(tool_call_update(
                    &self.session,
                    &call.id,
                    status,
                    content,
                    &output.text,
                )));
            }
            Event::ToolDenied { call, reason } => {
                // One refused before it could run is new to the client, which shows
                // nothing of an update to a call it does not know.
                let known = self
                    .announced
                    .lock()
                    .is_ok_and(|announced| announced.contains_key(&call.id));
                if !known {
                    self.announce(&call, "pending");
                }
                if let Ok(mut changing) = self.changing.lock() {
                    changing.remove(&call.id);
                }
                self.has_ended(&call.id);
                self.server.send(&Message::Notification(tool_call_update(
                    &self.session,
                    &call.id,
                    "failed",
                    Vec::new(),
                    &reason,
                )));
            }
            Event::Finished { last_request, .. } => {
                self.reported.store(true, Ordering::SeqCst);
                self.report_context(last_request);
            }
            Event::PlanUpdated { update } => {
                self.server
                    .send(&Message::Notification(plan_update(&self.session, &update)));
            }
            Event::CallRepaired { .. }
            | Event::ToolRewritten { .. }
            | Event::ContextPruned { .. }
            | Event::ContextCompacted { .. }
            | Event::LimitWait { .. }
            | Event::LimitWaitEnded { .. }
            | Event::ProviderRetryFinished { .. } => {}
            Event::Notice { text } => self.tell(&text),
            // The answer goes on after a question the client does not see.
            Event::VerificationRequested => {
                if let Ok(mut text) = self.answer.lock() {
                    text.break_next();
                }
            }
            // Without this a turn that waits on a failing provider looks hung.
            Event::ProviderRetry {
                next_attempt,
                max_attempts,
                delay,
                kind,
                ..
            } => {
                let why = rune_net::error::retry_words(
                    kind,
                    &self.setup.endpoint.base_url,
                    "trying again",
                    delay,
                    (next_attempt, max_attempts),
                );
                self.tell(&match why.strip_prefix("cannot ") {
                    Some(rest) => format!("Cannot {rest}."),
                    None => format!("The {why}."),
                });
            }
        }
    }

    fn execute(&self, name: &str, arguments: &Value) -> Result<ToolOutput> {
        self.execute_with_context(name, arguments, &self.context)
    }

    fn execute_with_context(
        &self,
        name: &str,
        arguments: &Value,
        context: &ExecutionContext,
    ) -> Result<ToolOutput> {
        let watched = self.passing_on_progress(name, context);
        rune_tools::hosts::run_asking(
            watched.as_ref().unwrap_or(context),
            arguments,
            |context| self.run_call(name, arguments, context),
            |host| self.ask_about_host(host, arguments),
        )
    }

    fn decide_with_arguments(
        &self,
        name: &str,
        target: Option<&str>,
        arguments: &Value,
    ) -> (Outcome, String) {
        let _one = self.one_decision();
        let proposed = (arguments.clone(), self.diffs(name, arguments));
        if let Ok(mut slot) = self.proposed.lock() {
            *slot = proposed;
        }
        let decision = self.settle(name, target, arguments);
        if let Ok(mut slot) = self.proposed.lock() {
            *slot = Default::default();
        }
        decision
    }

    fn decide(&self, name: &str, target: Option<&str>) -> (Outcome, String) {
        self.settle(name, target, &Value::Null)
    }

    fn decide_quietly(&self, name: &str, target: Option<&str>) -> Outcome {
        let (mode, planning) = self.mode_now();
        if self.refused_by_plan(planning, name) {
            return Outcome::Deny;
        }
        turn::decide_call_in_workspace(
            &self.rules_in(mode),
            mode,
            name,
            target,
            self.context.workspace(),
        )
        .0
    }

    fn context(&self) -> ExecutionContext {
        self.context.clone()
    }

    fn limits(&self) -> BudgetSet {
        self.setup.limits.clone()
    }

    fn cancellation(&self) -> Cancellation {
        self.cancellation.clone()
    }

    fn steering(&self) -> &SteeringQueue {
        self.steering.as_ref()
    }
}

/// Reads the tools a session request defines, which may not take the name of a
/// built-in tool or of one of the session's MCP tools.
fn host_tools(
    setup: &Setup,
    params: &Value,
    mcp: Option<&Client>,
) -> std::result::Result<Vec<HostTool>, RpcError> {
    let mut reserved: Vec<String> = setup
        .registry
        .all_schemas()
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    if let Some(client) = mcp {
        reserved.extend(client.tools().into_iter().map(|tool| tool.name));
    }
    crate::host_tools::parse(params, &reserved)
}

/// Returns the text a prompt sends the model: a custom command's expansion
/// when the prompt starts with `/name` and a command has that name, else the
/// prompt itself. With it goes the part that speaks for the user: neither what a
/// command of the project says nor an attached file does.
fn expand_command<W: Write + Send + 'static>(
    server: &Server<W>,
    workspace: &Utf8Path,
    prompt: &Prompt,
) -> (String, String) {
    let as_it_is = || (prompt.text.clone(), prompt.typed.clone());
    let named = |text: &str| -> Option<(String, String)> {
        let rest = text.strip_prefix('/')?;
        let (name, arguments) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        Some((name.to_owned(), arguments.to_owned()))
    };
    let (Some((name, arguments)), Some((_, own))) = (named(&prompt.text), named(&prompt.typed))
    else {
        return as_it_is();
    };
    let commands = server.custom_commands(workspace);
    let Some(command) = commands.iter().find(|command| command.name == name) else {
        return as_it_is();
    };
    let expand = |arguments: &str| {
        rune_context::commands::split_arguments(arguments)
            .and_then(|arguments| command.expand(&arguments))
            .ok()
    };
    let Some(text) = expand(&arguments) else {
        return as_it_is();
    };
    let typed = match command.origin {
        rune_context::commands::Origin::Project => None,
        _ => expand(&own),
    };
    (text, typed.unwrap_or_else(|| prompt.typed.clone()))
}

/// The streamed text of one step, as the client has been sent it.
///
/// A client appends every chunk and cannot take one back. A step that restarts
/// after a failed attempt streams its text again from the beginning, so the
/// part of the retry the client already has is not sent a second time. A retry
/// worded differently cannot remove the failed attempt's words either, so it is
/// sent whole after a paragraph break, where it reads as a fresh start rather
/// than being spliced into a sentence it never wrote.
#[derive(Debug, Default)]
struct StreamedStep {
    /// Text sent to the client during this step.
    sent: String,
    /// Text of a retried attempt, while it still repeats `sent`.
    retry: Option<String>,
    /// Whether the next text starts a paragraph of its own.
    breaks: bool,
}

impl StreamedStep {
    /// Starts a new step.
    fn begin(&mut self) {
        self.sent.clear();
        self.retry = None;
    }

    /// Has the next step's text start a new paragraph after what was sent.
    fn break_next(&mut self) {
        self.breaks = !self.sent.is_empty();
    }

    /// Starts another attempt at the current step.
    fn restart(&mut self) {
        self.retry = Some(String::new());
    }

    /// Takes a delta and returns what, if anything, to send for it.
    fn accept(&mut self, delta: &str) -> Option<String> {
        let Some(retry) = self.retry.as_mut() else {
            self.sent.push_str(delta);
            return Some(if std::mem::take(&mut self.breaks) {
                format!("\n\n{delta}")
            } else {
                delta.to_owned()
            });
        };
        retry.push_str(delta);
        if self.sent.starts_with(retry.as_str()) {
            return None;
        }
        let fresh = match retry.strip_prefix(self.sent.as_str()) {
            Some(beyond) => beyond.to_owned(),
            None => format!("\n\n{retry}"),
        };
        self.sent.push_str(&fresh);
        self.retry = None;
        Some(fresh)
    }
}

/// Returns what a turn used, children and helpers included, in the protocol's
/// words. A client may take the first three for given, so without both parts
/// there is none.
fn turn_usage(usage: &Usage) -> Option<Value> {
    let (input, output) = (usage.input_tokens?, usage.output_tokens?);
    let mut said = json!({
        "totalTokens": input.saturating_add(output),
        "inputTokens": input,
        "outputTokens": output,
    });
    for (name, count) in [
        ("cachedReadTokens", usage.cache_read_tokens),
        ("cachedWriteTokens", usage.cache_write_tokens),
        ("thoughtTokens", usage.reasoning_tokens),
    ] {
        if let Some(count) = count {
            said[name] = count.into();
        }
    }
    Some(said)
}

/// Returns the token count reported in a usage update, when the provider counted the
/// request.
fn reported_tokens(usage: Usage) -> Option<u64> {
    let input = usage.input_tokens?;
    Some(input.saturating_add(usage.output_tokens.unwrap_or(0)))
}

/// Reads a required string member.
fn string_field(params: &Value, name: &str) -> std::result::Result<String, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Err(RpcError::from_rune(&RuneError::missing_field(name))),
        Some(Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(RpcError::from_rune(&RuneError::invalid_field(
            name,
            format!("`{name}` must be a string"),
        ))),
    }
}

/// Reads an optional string member.
fn optional_string(params: &Value, name: &str) -> std::result::Result<Option<String>, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(RpcError::from_rune(&RuneError::invalid_field(
            name,
            format!("`{name}` must be a string"),
        ))),
    }
}

/// Reads the additional workspace roots a request asks for.
fn additional_roots(params: &Value) -> std::result::Result<Vec<Utf8PathBuf>, RpcError> {
    let Some(value) = params.get("additionalDirectories") else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let Some(list) = value.as_array() else {
        return Err(RpcError::from_rune(&RuneError::invalid_field(
            "additionalDirectories",
            "must be an array of absolute paths",
        )));
    };
    let mut roots = Vec::with_capacity(list.len());
    for entry in list {
        let Some(text) = entry.as_str() else {
            return Err(RpcError::from_rune(&RuneError::invalid_field(
                "additionalDirectories",
                "every entry must be a string",
            )));
        };
        let path = Utf8PathBuf::from(text);
        require_absolute(&path, "additionalDirectories")?;
        roots.push(path);
    }
    Ok(roots)
}

/// Reads the options a session is to start with, by their identifiers.
///
/// One of a kind Rune does not have is left out, since the client may know more kinds.
fn initial_options(params: &Value) -> std::result::Result<Vec<(String, String)>, RpcError> {
    const FIELD: &str = "configOptions";
    let wrong = |why: &str| RpcError::from_rune(&RuneError::invalid_field(FIELD, why));
    let Some(given) = params.get(FIELD).filter(|given| !given.is_null()) else {
        return Ok(Vec::new());
    };
    let given = given
        .as_array()
        .ok_or_else(|| wrong("must be an array of options with their values"))?;
    let mut seen = SortedSet::new();
    let mut chosen = Vec::new();
    for entry in given {
        let id = entry
            .get("configId")
            .and_then(Value::as_str)
            .ok_or_else(|| wrong("must name the `configId` of each option"))?;
        if !seen.insert(id.to_owned()) {
            return Err(wrong("must name each option once"));
        }
        let is_switch = entry.get("type").and_then(Value::as_str) == Some("boolean");
        match entry.get("value") {
            Some(Value::String(value)) if !is_switch => {
                chosen.push((id.to_owned(), value.clone()));
            }
            Some(Value::Bool(_)) if is_switch => {}
            _ => return Err(wrong("must give each option a value of its type")),
        }
    }
    Ok(chosen)
}

/// Rejects a folder nothing can work in. One that is not there would be made by
/// the first file written to it.
fn require_folder(path: &Utf8PathBuf, field: &str) -> std::result::Result<(), RpcError> {
    require_absolute(path, field)?;
    let shown = rune_core::paths::display_path(path.as_str());
    let (what, hint) = match std::fs::metadata(path) {
        Ok(found) if found.is_dir() => return Ok(()),
        Ok(_) => (format!("{shown} is a file, not a folder"), "name a folder"),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (
            format!("the folder {shown} does not exist"),
            "if the project was moved or renamed, open the session with the folder it is in now",
        ),
        Err(err) => (
            format!("the folder {shown} cannot be opened: {err}"),
            "check that Rune may read it",
        ),
    };
    Err(RpcError::from_rune(
        &RuneError::invalid_field(field, what).with_hint(hint),
    ))
}

/// Rejects a relative path in a member the protocol requires to be absolute.
fn require_absolute(path: &Utf8PathBuf, field: &str) -> std::result::Result<(), RpcError> {
    if path.is_absolute() {
        return Ok(());
    }
    Err(RpcError::from_rune(&RuneError::invalid_field(
        field,
        format!("`{path}` is not an absolute path"),
    )))
}

#[cfg(test)]
fn prompt_text(params: &Value) -> std::result::Result<String, RpcError> {
    Prompt::parse(params, Dialect::ChatCompletions.provider()).map(|prompt| prompt.text)
}

#[cfg(all(test, unix))]
#[path = "output_failure_tests.rs"]
mod output_failure_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_image_wrapper_forwards_every_provider_method() {
        let dropped = rune_net::provider::forwarding::unforwarded(|dialect| {
            // The probe outlives the check, as a connection's dialect outlives
            // its turns.
            Box::new(WithImages {
                dialect: Box::leak(dialect),
                images: Arc::default(),
            })
        });
        assert!(dropped.is_empty(), "WithImages drops {dropped:?}");
    }

    /// Between a turn's answer and the end of its thread the session is still held.
    /// A client that acts on the answer at once must not be told that a turn runs.
    #[test]
    fn a_session_is_free_once_its_answer_is_out() {
        let root = tempfile::tempdir().expect("tempdir");
        let path = Utf8PathBuf::from_path_buf(root.path().to_owned()).expect("UTF-8 path");
        let config = ServerConfig::new(
            Paths {
                config_root: path.join("config"),
                state_root: path.join("state"),
                data_root: path.join("data"),
            },
            path,
            Endpoint::new("http://127.0.0.1:1", "test-key"),
            "test/model",
        )
        .expect("config");
        let server = Arc::new(Server::new(config, Vec::new()).expect("server"));
        let hold = |active: Active| {
            let mut turns = server.active.lock().expect("active");
            turns.insert("s".to_owned(), active);
        };
        hold(Active::starting());
        assert!(server.is_busy("s"), "a running turn is not waited for");

        hold(Active::default());
        let writer = Arc::clone(&server);
        let ending = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            writer.active.lock().expect("active").remove("s");
            writer.settled.notify_all();
        });
        assert!(!server.is_busy("s"));
        ending.join().expect("ended");
    }

    fn server(root: &tempfile::TempDir, deadline: Option<u64>) -> Server<Vec<u8>> {
        let path = Utf8PathBuf::from_path_buf(root.path().to_owned()).expect("UTF-8 path");
        let mut config = ServerConfig::new(
            Paths {
                config_root: path.join("config"),
                state_root: path.join("state"),
                data_root: path.join("data"),
            },
            path,
            Endpoint::new("http://127.0.0.1:1", "test-key"),
            "test/model",
        )
        .expect("config");
        if let Some(deadline) = deadline {
            config
                .limits
                .set(
                    LimitName::AcpPermissionTimeoutMs,
                    rune_core::budget::Budget::Bounded(deadline),
                    Layer::User,
                )
                .expect("deadline");
        }
        Server::new(config, Vec::new()).expect("server")
    }

    #[test]
    fn a_question_past_its_deadline_is_forgotten_and_withdrawn() {
        let root = tempfile::tempdir().expect("tempdir");
        let server = server(&root, Some(0));
        let answer = server.ask(
            "session/request_permission",
            json!({}),
            &Cancellation::new(),
        );
        assert!(matches!(answer, Err(NoAnswer::TimedOut(0))));
        assert!(server.pending.lock().expect("pending").is_empty());
        server.resolve(Response::ok(Id::Number(1), json!({})));
        let writer = server.writer.into_inner().expect("writer");
        let written = String::from_utf8(writer.into_inner()).expect("text");
        let withdrawn = written.lines().last().expect("a frame");
        assert!(withdrawn.contains("$/cancel_request"), "{written}");
        assert!(withdrawn.contains(r#""requestId":1"#), "{written}");
    }

    #[test]
    fn without_a_deadline_only_an_answer_or_the_end_of_the_turn_ends_a_question() {
        let root = tempfile::tempdir().expect("tempdir");
        let server = server(&root, None);
        let limit = server.config.limits.get(LimitName::AcpPermissionTimeoutMs);
        assert_eq!(limit.value(), None, "the shipped default waits");
        let ask = |answer: &dyn Fn(&Cancellation)| {
            let cancellation = Cancellation::new();
            answer(&cancellation);
            server.ask("session/request_permission", json!({}), &cancellation)
        };
        std::thread::scope(|scope| {
            let answering = scope.spawn(|| {
                loop {
                    let asked = server
                        .pending
                        .lock()
                        .expect("pending")
                        .keys()
                        .next()
                        .copied();
                    if let Some(id) = asked {
                        server.resolve(Response::ok(Id::Number(id), json!({"yes": true})));
                        break;
                    }
                    std::thread::yield_now();
                }
            });
            let answer = ask(&|_| {});
            assert!(matches!(answer, Ok(value) if value["yes"] == true));
            answering.join().expect("answered");
        });
        assert!(matches!(ask(&Cancellation::cancel), Err(NoAnswer::None)));
    }

    #[test]
    fn stop_reasons_map_to_the_protocol_names() {
        assert_eq!(stop_reason(StopReason::Completed), "end_turn");
        assert_eq!(stop_reason(StopReason::Cancelled), "cancelled");
        assert_eq!(stop_reason(StopReason::OutputLimit), "max_tokens");
        assert_eq!(stop_reason(StopReason::StepLimit), "max_turn_requests");
        assert_eq!(stop_reason(StopReason::Refused), "refusal");
        assert_eq!(stop_reason(StopReason::ContentFilter), "refusal");
    }

    #[test]
    fn a_dialect_round_trips_through_its_name() {
        for dialect in [
            Dialect::ChatCompletions,
            Dialect::Responses,
            Dialect::Anthropic,
            Dialect::Gemini,
        ] {
            assert_eq!(Dialect::from_name(dialect.name()), Some(dialect));
            assert!(!dialect.provider().name().is_empty());
        }
        assert_eq!(Dialect::from_name("nope"), None);
        assert_eq!(Dialect::from_name("chatgpt"), None);
    }

    #[test]
    fn a_prompt_without_text_is_rejected() {
        let error = prompt_text(&json!({"prompt": [{"type": "text", "text": "   "}]}))
            .expect_err("rejected");
        assert_eq!(error.code, crate::jsonrpc::INVALID_PARAMS);
    }

    #[test]
    fn a_missing_prompt_is_rejected() {
        let error = prompt_text(&json!({})).expect_err("rejected");
        assert_eq!(error.code, crate::jsonrpc::INVALID_PARAMS);
    }

    #[test]
    fn malformed_text_blocks_are_rejected_even_alongside_valid_text() {
        for malformed in [
            json!({"type": "text"}),
            json!({"type": "text", "text": null}),
            json!({"type": "text", "text": 42}),
            json!({"type": "text", "text": true}),
            json!({"type": "text", "text": []}),
            json!({"type": "text", "text": {}}),
        ] {
            for index in 0..2 {
                let valid = json!({"type": "text", "text": "valid"});
                let blocks = if index == 0 {
                    json!([malformed, valid])
                } else {
                    json!([valid, malformed])
                };
                let error = prompt_text(&json!({"prompt": blocks})).expect_err("rejected");
                assert_eq!(error.code, crate::jsonrpc::INVALID_PARAMS);
                assert!(error.message.contains(&format!("prompt[{index}].text")));
                assert!(error.message.contains("must be a string"));
            }
        }
    }

    #[test]
    fn prompt_blocks_are_joined_with_a_blank_line() {
        let text = prompt_text(&json!({
            "prompt": [
                {"type": "text", "text": "one"},
                {"type": "resource", "resource": {"uri": "file:///a", "text": "two"}},
            ]
        }))
        .expect("text");
        assert_eq!(text, "one\n\ntwo");
    }

    #[test]
    fn an_unsupported_block_type_is_reported() {
        let error = prompt_text(&json!({"prompt": [{"type": "audio", "data": "x"}]}))
            .expect_err("rejected");
        assert_eq!(error.code, crate::jsonrpc::INVALID_PARAMS);
    }

    #[test]
    fn a_relative_working_directory_is_rejected() {
        let error = require_absolute(&Utf8PathBuf::from("relative"), "cwd").expect_err("rejected");
        assert_eq!(error.code, crate::jsonrpc::INVALID_PARAMS);
    }

    #[test]
    fn additional_roots_must_be_absolute() {
        let error =
            additional_roots(&json!({"additionalDirectories": ["nope"]})).expect_err("rejected");
        assert_eq!(error.code, crate::jsonrpc::INVALID_PARAMS);
        // An absolute path is spelled differently per platform, so the fixture
        // is built rather than written as one shape.
        let absolute = std::env::temp_dir().to_string_lossy().into_owned();
        let roots =
            additional_roots(&json!({ "additionalDirectories": [absolute] })).expect("roots");
        assert_eq!(roots.len(), 1);
    }

    #[test]
    fn reopening_applies_only_configured_and_current_request_roots() {
        for method in ["session/load", "session/resume"] {
            for with_configured_root in [false, true] {
                let root = tempfile::tempdir().expect("tempdir");
                let path = |name: &str| {
                    Utf8PathBuf::from_path_buf(root.path().join(name)).expect("UTF-8 path")
                };
                let workspace = path("workspace");
                std::fs::create_dir(&workspace).expect("workspace");
                let configured = path("configured");
                let original = path("original");
                let requested = path("requested");
                let replacement = path("replacement");
                let mut config = ServerConfig::new(
                    Paths {
                        config_root: path("config"),
                        state_root: path("state"),
                        data_root: path("data"),
                    },
                    workspace.clone(),
                    Endpoint::new("http://127.0.0.1:1", "test-key"),
                    "test/model",
                )
                .expect("config");
                if with_configured_root {
                    config.additional_roots.push(configured.clone());
                }
                let defaults = config.additional_roots.clone();
                let server = Arc::new(Server::new(config, Vec::new()).expect("server"));
                server
                    .initialize(&json!({"protocolVersion": PROTOCOL_VERSION}))
                    .expect("initialize");
                let created = server
                    .new_session(&json!({"additionalDirectories": [original]}))
                    .expect("create");
                let id = created["sessionId"].as_str().expect("session id");
                server
                    .close_session(&json!({"sessionId": id}))
                    .expect("close");

                let assert_roots = |additional: &[Utf8PathBuf]| {
                    let sessions = server.lock_sessions().expect("sessions");
                    let snapshot = sessions.snapshot(id).expect("snapshot");
                    // It is reopened under the full name of the folder, which is recorded.
                    let named = rune_policy::trust::canonical_workspace;
                    assert_eq!(named(snapshot.context.workspace()), named(&workspace));
                    assert_eq!(snapshot.context.additional_roots, additional);
                    assert_eq!(
                        sessions.get(id).expect("session").additional_roots(),
                        additional
                    );
                };
                let mut expected = defaults.clone();
                expected.push(requested.clone());
                let mut request_roots = expected.clone();
                request_roots.push(requested.clone());
                server
                    .handle(
                        method,
                        &json!({"sessionId": id, "additionalDirectories": request_roots}),
                        None,
                    )
                    .expect("reopen closed session");
                assert_roots(&expected);

                for invalid in [json!(["relative"]), json!([42]), json!("invalid")] {
                    let error = server
                        .handle(
                            method,
                            &json!({"sessionId": id, "additionalDirectories": invalid}),
                            None,
                        )
                        .expect_err("invalid roots");
                    assert_eq!(error.code, crate::jsonrpc::INVALID_PARAMS);
                    assert_roots(&expected);
                }

                server
                    .handle(
                        method,
                        &json!({"sessionId": id, "additionalDirectories": [replacement]}),
                        None,
                    )
                    .expect("reopen held session");
                expected = defaults.clone();
                expected.push(replacement);
                assert_roots(&expected);

                for mut params in [
                    json!({}),
                    json!({"additionalDirectories": null}),
                    json!({"additionalDirectories": []}),
                ] {
                    // Restore a request root before each removal check.
                    server
                        .handle(
                            method,
                            &json!({"sessionId": id, "additionalDirectories": [requested]}),
                            None,
                        )
                        .expect("restore request root");
                    params["sessionId"] = json!(id);
                    server
                        .handle(method, &params, None)
                        .expect("clear request roots");
                    assert_roots(&defaults);
                }
            }
        }
    }

    #[test]
    fn a_missing_string_member_is_a_missing_field() {
        let error = string_field(&json!({}), "sessionId").expect_err("rejected");
        assert_eq!(error.data.expect("data")["code"], "missing_field");
    }

    #[test]
    fn a_usage_update_counts_both_directions() {
        let usage = Usage {
            input_tokens: Some(10),
            output_tokens: Some(5),
            ..Usage::default()
        };
        assert_eq!(reported_tokens(usage), Some(15));
        assert_eq!(reported_tokens(Usage::default()), None);
    }

    #[test]
    fn a_configured_capacity_belongs_only_to_the_default_model_even_offline() {
        let root = tempfile::tempdir().expect("tempdir");
        let path = Utf8PathBuf::from_path_buf(root.path().to_owned()).expect("UTF-8 path");
        let mut endpoint = Endpoint::new("http://127.0.0.1:1", "test-key");
        endpoint.offline = true;
        let config = ServerConfig::new(
            Paths {
                config_root: path.join("config"),
                state_root: path.join("state"),
                data_root: path.join("data"),
            },
            path,
            endpoint,
            "test/model",
        )
        .expect("config")
        .with_context_window(8192);
        let server = Setup::new(config);
        assert_eq!(server.context_window("test/model"), 8192);
        assert!(server.model_catalog.get().is_none());
        assert_eq!(
            server.context_window("other/model"),
            rune_net::catalog::DEFAULT_CONTEXT_WINDOW
        );
        assert_eq!(server.context_window("test/model"), 8192);
    }

    #[test]
    fn a_retry_that_repeats_the_failed_attempt_sends_only_what_is_new() {
        let mut step = StreamedStep::default();
        assert_eq!(step.accept("Hello ").as_deref(), Some("Hello "));
        assert_eq!(step.accept("wor").as_deref(), Some("wor"));
        step.restart();
        assert_eq!(step.accept("Hello "), None);
        assert_eq!(step.accept("world").as_deref(), Some("ld"));
        assert_eq!(step.accept("!").as_deref(), Some("!"));
    }

    #[test]
    fn a_retry_worded_differently_starts_a_new_paragraph() {
        let mut step = StreamedStep::default();
        step.accept("the file has");
        step.restart();
        assert_eq!(step.accept("the file "), None);
        assert_eq!(step.accept("holds").as_deref(), Some("\n\nthe file holds"));
        assert_eq!(step.accept(" two").as_deref(), Some(" two"));
    }

    #[test]
    fn a_retry_after_a_failure_that_sent_nothing_is_sent_as_it_arrives() {
        let mut step = StreamedStep::default();
        step.restart();
        assert_eq!(step.accept("first").as_deref(), Some("first"));
        assert_eq!(step.accept(" words").as_deref(), Some(" words"));
    }

    #[test]
    fn a_new_step_is_sent_whole() {
        let mut step = StreamedStep::default();
        step.accept("same words");
        step.begin();
        assert_eq!(step.accept("same words").as_deref(), Some("same words"));
    }
}
